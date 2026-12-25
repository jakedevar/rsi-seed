//! #7857: one update hook per connection, installed at open; caches subscribe.

use rusqlite::Connection;
use rusqlite::hooks::Action;
use std::sync::{Arc, Mutex, PoisonError};

type UpdateListener = Box<dyn Fn(Action, &str, &str, i64) + Send>;

#[derive(Clone, Default)]
pub(crate) struct UpdateHookFanout(Arc<Mutex<Vec<UpdateListener>>>);

impl UpdateHookFanout {
    pub(crate) fn install(conn: &mut Connection) -> rusqlite::Result<Self> {
        let fanout = Self::default();
        fanout.attach(conn).map(|()| fanout)
    }

    pub(crate) fn attach(&self, conn: &mut Connection) -> rusqlite::Result<()> {
        let l = self.clone();
        conn.update_hook(Some(move |a, d: &str, t: &str, id| l.notify(a, d, t, id)))
    }

    pub(crate) fn subscribe(&self, listener: impl Fn(Action, &str, &str, i64) + Send + 'static) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Box::new(listener));
    }

    fn notify(&self, action: Action, database: &str, table: &str, rowid: i64) {
        for listener in self.0.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            listener(action, database, table, rowid);
        }
    }
}

impl super::Store {
    /// Observe candidate changes on the existing connection fanout. These
    /// callbacks run inside SQLite (even for rolled-back writes). Only record
    /// rowids here. Read the rows back after the operation, before releasing
    /// the store, to publish committed values in order.
    pub fn observe_session_rows(
        &self,
        session: impl Fn(i64) + Send + 'static,
        event: impl Fn(i64) + Send + 'static,
    ) {
        self.update_hooks
            .subscribe(move |action, database, table, rowid| {
                if database == "main" {
                    match table {
                        "sessions" => session(rowid),
                        "conversation_events" if action == Action::SQLITE_INSERT => event(rowid),
                        _ => {}
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn counting(fanout: &UpdateHookFanout, table: &'static str) -> Arc<AtomicI64> {
        let seen = Arc::new(AtomicI64::new(0));
        let counter = Arc::clone(&seen);
        fanout.subscribe(move |_, database, written, _| {
            if database == "main" && written == table {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });
        seen
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn every_subscriber_sees_each_row_write() {
        let mut conn = Connection::open_in_memory().unwrap();
        let fanout = UpdateHookFanout::install(&mut conn).unwrap();
        conn.execute_batch("CREATE TABLE a(x); CREATE TABLE b(x);")
            .unwrap();
        let first = counting(&fanout, "a");
        let second = counting(&fanout, "a");
        let other = counting(&fanout, "b");
        conn.execute_batch(
            "INSERT INTO a VALUES (1), (2); UPDATE a SET x = 3; INSERT INTO b VALUES (1);",
        )
        .unwrap();
        assert_eq!(first.load(Ordering::Relaxed), 4);
        assert_eq!(second.load(Ordering::Relaxed), 4);
        assert_eq!(other.load(Ordering::Relaxed), 1);
    }

    fn insert_session(store: &crate::store::Store, at: &str) {
        store
            .conn
            .execute(
                "INSERT INTO sessions (id, query, working_dir, status, created_at, updated_at)
                 VALUES (?1, 'hook test', '/tmp', 'Completed', ?2, ?2)",
                rusqlite::params![uuid::Uuid::new_v4().to_string(), at],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn live_rows_read_back_only_committed_transcript_values() {
        let store = crate::store::Store::open_in_memory().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        store.observe_session_rows(|_| {}, move |id| tx.send(id).unwrap());
        insert_session(&store, "2001-01-01T00:00:00Z");
        let insert = "INSERT INTO conversation_events
            (session_id,sequence,event_type,role,content,created_at)
            SELECT id,1,'Message','Assistant','answer',created_at FROM sessions";
        let tx = store.conn.unchecked_transaction().unwrap();
        tx.execute(insert, []).unwrap();
        tx.rollback().unwrap();
        assert!(
            store
                .load_event_by_id(rx.try_recv().unwrap())
                .unwrap()
                .is_none()
        );

        store.conn.execute(insert, []).unwrap();
        let event = store
            .load_event_by_id(rx.try_recv().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(store.load_events(event.session_id).unwrap()).unwrap(),
            serde_json::json!([event])
        );
        assert!(rx.try_recv().is_err());
    }

    fn latest(store: &crate::store::Store) -> Option<String> {
        store
            .latest_session_activity_at()
            .unwrap()
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn intent_inputs_then_session_activity_both_track_session_writes() {
        let store = crate::store::Store::open_in_memory().unwrap();
        let before = store.manager_intent_input_version().unwrap().unwrap();
        assert_eq!(latest(&store), None);
        insert_session(&store, "2001-01-01T00:00:00Z");
        assert_eq!(latest(&store).as_deref(), Some("2001-01-01T00:00:00Z"));
        insert_session(&store, "2002-01-01T00:00:00Z");
        assert_eq!(latest(&store).as_deref(), Some("2002-01-01T00:00:00Z"));
        assert_ne!(
            store.manager_intent_input_version().unwrap().unwrap(),
            before
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn session_activity_then_intent_inputs_both_track_session_writes() {
        let store = crate::store::Store::open_in_memory().unwrap();
        assert_eq!(latest(&store), None);
        let before = store.manager_intent_input_version().unwrap().unwrap();
        insert_session(&store, "2003-01-01T00:00:00Z");
        assert_ne!(
            store.manager_intent_input_version().unwrap().unwrap(),
            before
        );
        assert_eq!(latest(&store).as_deref(), Some("2003-01-01T00:00:00Z"));
    }
}
