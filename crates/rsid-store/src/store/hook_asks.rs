//! #8739: the book of permission prompts headless sessions could not show a person.
//! #8739: one JSON document under the `hook_asks.book` setting, like `mcp.project_approvals`.

use chrono::{DateTime, Utc};
use rsi_common::hook_ask::{
    AnswerHookAskRequestV1, BOOK_KEY, HookAskBook, HookAskV1, HookAskVerdict,
    ListHookAsksRequestV1, ListHookAsksResultV1, MAX_TODO_SESSIONS, ResolveHookAskParams,
    ResolveHookAskResponse,
};
use rsi_common::operator_todos::OPERATOR_TODO_CLOSED;
use rsi_common::types::SessionStatus;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Store;
use crate::error::{DaemonError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerHookAskResultV1 {
    pub ask: HookAskV1,
    pub changed: bool,
    /// #8739: whether the answer was queued as operator mail for the session.
    pub delivered: bool,
}

impl Store {
    fn stored_hook_ask_book(&self) -> Result<HookAskBook> {
        HookAskBook::parse(self.get_daemon_setting(BOOK_KEY)?.as_deref())
            .map_err(|why| DaemonError::Store(format!("hook_ask_book_unreadable: {why}")))
    }

    fn save_hook_ask_book(&self, book: &HookAskBook) -> Result<()> {
        self.set_daemon_setting(BOOK_KEY, &serde_json::to_string(book)?)
    }

    /// #8739: operator mail cannot reach an archived or deleted session, so neither can an answer.
    fn hook_ask_session_ended(&self, session_id: Uuid) -> bool {
        match self.get_session(session_id) {
            Ok(Some(session)) => matches!(
                session.status,
                SessionStatus::Archived | SessionStatus::Deleted
            ),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn hook_ask_book(&self) -> Result<(HookAskBook, usize)> {
        let mut book = self.stored_hook_ask_book()?;
        let retired = book.retire_sessions(|session| self.hook_ask_session_ended(session));
        Ok((book, retired))
    }

    /// #8739: the operator's list shows one item per session, for a bounded number of sessions; the book holds every ask.
    fn sync_hook_ask_todos(&self, book: &HookAskBook) {
        let sessions = book.pending_by_session();
        let shown: Vec<_> = sessions.iter().take(MAX_TODO_SESSIONS).collect();
        let open = match self.operator_todo_hook_ask_open() {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(%error, "hook ask to-do items could not be read");
                return;
            }
        };
        for (id, key) in open {
            if shown.iter().any(|entry| entry.todo_key() == key) {
                continue;
            }
            if let Err(error) = self
                .operator_todo_hook_ask_close(id, "no pending hook ask is left behind this item")
            {
                tracing::warn!(%error, "a settled hook ask to-do item was not closed");
            }
        }
        for entry in shown {
            let session = self.get_session(entry.session_id).ok().flatten();
            let name = session
                .as_ref()
                .and_then(|session| session.title.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| entry.session_id.to_string());
            let link = format!("session:{}", entry.session_id);
            match self.operator_todo_hook_ask_upsert(
                &entry.todo_key(),
                session.and_then(|session| session.project_id),
                &entry.todo_title(&name),
                &entry.todo_how(),
                Some(&link),
            ) {
                Ok(_) => {}
                Err(error) if error.to_string().contains(OPERATOR_TODO_CLOSED) => {}
                Err(error) => {
                    tracing::warn!(session = %entry.session_id, %error, "pending hook asks have no operator to-do item");
                }
            }
        }
    }

    /// #8739: the caller is the token-resolved session; nothing here allows without the operator's answer.
    ///
    /// # Errors
    /// An unreadable book or a persistence error; the permission tool then denies.
    pub fn hook_ask_resolve(
        &self,
        session_id: Uuid,
        params: &ResolveHookAskParams,
        new_id: Uuid,
        now: DateTime<Utc>,
        hook_message: Option<&str>,
    ) -> Result<ResolveHookAskResponse> {
        let (mut book, retired) = self.hook_ask_book()?;
        let verdict = book.resolve_with_reason(
            session_id,
            &params.tool_name,
            &params.input,
            new_id,
            now,
            hook_message,
        );
        let unchanged = matches!(
            verdict,
            HookAskVerdict::Denied(_) | HookAskVerdict::Unraised(_)
        );
        if retired > 0 || !unchanged {
            self.save_hook_ask_book(&book)?;
        }
        if retired > 0 || matches!(verdict, HookAskVerdict::Unanswerable { raised: true, .. }) {
            self.sync_hook_ask_todos(&book);
        }
        Ok(verdict.response(&params.tool_name, &params.input))
    }

    /// # Errors
    /// An unreadable book.
    pub fn hook_ask_would_raise(
        &self,
        session_id: Uuid,
        params: &ResolveHookAskParams,
    ) -> Result<bool> {
        Ok(self
            .stored_hook_ask_book()?
            .would_raise(session_id, &params.tool_name, &params.input))
    }

    /// #8739: drop every ask of a session that has ended and bring the operator's items in line.
    ///
    /// # Errors
    /// An unreadable book or a persistence error.
    pub fn hook_ask_retire_ended(&self) -> Result<usize> {
        if self.get_daemon_setting(BOOK_KEY)?.is_none() {
            return Ok(0);
        }
        let (book, retired) = self.hook_ask_book()?;
        if retired > 0 {
            self.save_hook_ask_book(&book)?;
            self.sync_hook_ask_todos(&book);
        }
        Ok(retired)
    }

    /// # Errors
    /// An unreadable book or a persistence error.
    pub fn hook_ask_list(&self, request: &ListHookAsksRequestV1) -> Result<ListHookAsksResultV1> {
        self.hook_ask_retire_ended()?;
        Ok(ListHookAsksResultV1 {
            asks: self.stored_hook_ask_book()?.list(request),
        })
    }

    /// #8739: operator-only; the RPC handler refuses every tokened caller before this runs.
    ///
    /// # Errors
    /// `hook_ask_not_found`, `hook_ask_not_pending`, an unreadable book or a persistence error.
    pub fn hook_ask_answer(
        &mut self,
        request: &AnswerHookAskRequestV1,
        now: DateTime<Utc>,
    ) -> Result<AnswerHookAskResultV1> {
        self.hook_ask_retire_ended()?;
        let mut book = self.stored_hook_ask_book()?;
        let (ask, changed) = book
            .answer(request.id, request.answer, now)
            .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        if !changed {
            return Ok(AnswerHookAskResultV1 {
                ask,
                changed,
                delivered: false,
            });
        }
        self.save_hook_ask_book(&book)?;
        let delivered = match ask.answer_notice() {
            Some(notice) => self
                .queue_operator_message(ask.session_id, &notice, &ask.mail_key())
                .map_err(|error| {
                    tracing::warn!(ask = %ask.id, %error, "hook ask answer was recorded but not queued for its session");
                })
                .is_ok(),
            None => false,
        };
        self.sync_hook_ask_todos(&book);
        Ok(AnswerHookAskResultV1 {
            ask,
            changed,
            delivered,
        })
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
mod tests {
    use super::*;
    use crate::test_support::test_session;
    use rsi_common::hook_ask::{
        HookAskAnswer, HookAskBehavior, HookAskState, MAX_OPEN_PER_SESSION, MAX_OPEN_TOTAL,
        TODO_SCOPE,
    };
    use rsi_common::operator_todos::{
        OPERATOR_TODO_MAX_OPEN_PER_SCOPE, OPERATOR_TODO_OPERATOR, OperatorTodoStatusV1,
    };
    use rsi_common::types::SessionStatus;
    use serde_json::json;

    fn at(second: u32) -> DateTime<Utc> {
        format!("2026-01-02T03:04:{second:02}Z").parse().unwrap()
    }

    const REASON: &str = "guarded.txt needs a reviewer";

    fn store_with_session() -> (Store, Uuid) {
        let store = Store::open_in_memory().expect("store");
        let mut session = test_session(Uuid::from_u128(1), std::path::PathBuf::from("/repo"));
        session.title = Some("Fix the guarded file".into());
        store.insert_session(&session).expect("session");
        (store, session.id)
    }

    fn write(path: &str, content: &str) -> ResolveHookAskParams {
        ResolveHookAskParams {
            tool_name: "Write".into(),
            input: json!({"file_path": path, "content": content}),
            tool_use_id: Some("toolu_1".into()),
        }
    }

    fn open_todos(store: &Store) -> Vec<rsi_common::operator_todos::OperatorTodoV1> {
        let open = store.operator_todo_list(None).expect("todos").open;
        assert!(
            open.iter()
                .all(|todo| todo.status == OperatorTodoStatusV1::Open)
        );
        open
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn a_headless_ask_is_denied_with_the_typed_notice_and_raised_once_to_the_operator() {
        let (store, session) = store_with_session();
        let call = write("/repo/guarded.txt", "hi");
        let first = store
            .hook_ask_resolve(session, &call, Uuid::from_u128(10), at(1), Some(REASON))
            .unwrap();
        assert_eq!(first.behavior, HookAskBehavior::Deny);
        let notice = first.message.unwrap();
        assert!(notice.starts_with("[rsi:hook_ask_unanswerable_headless] "));
        assert!(notice.contains("Write on /repo/guarded.txt"));
        assert!(
            notice.contains(&format!("The hook said: {REASON}")),
            "{notice}"
        );
        let again = store
            .hook_ask_resolve(session, &call, Uuid::from_u128(11), at(2), None)
            .unwrap();
        assert_eq!(again.behavior, HookAskBehavior::Deny);

        let pending = store
            .hook_ask_list(&ListHookAsksRequestV1::default())
            .unwrap()
            .asks;
        assert_eq!(pending.len(), 1);
        let ask = &pending[0];
        assert_eq!((ask.id, ask.session_id), (Uuid::from_u128(10), session));
        assert_eq!(ask.tool_name, "Write");
        assert_eq!(ask.path.as_deref(), Some("/repo/guarded.txt"));
        assert_eq!((ask.state, ask.asks), (HookAskState::Pending, 2));
        assert_eq!(ask.hook_message.as_deref(), Some(REASON));

        let todos = open_todos(&store);
        assert_eq!(todos.len(), 1);
        let todo = &todos[0];
        assert_eq!(todo.added_by, "operator");
        assert_eq!(todo.scope, TODO_SCOPE);
        assert_eq!(
            todo.title,
            "Session Fix the guarded file waits for your answer to 1 permission prompt \
             (oldest: Write on /repo/guarded.txt)"
        );
        assert!(todo.how.contains(&session.to_string()), "{}", todo.how);
        assert!(
            todo.how.contains(&format!("Hook message: {REASON}.")),
            "{}",
            todo.how
        );
        assert!(
            todo.commands.is_empty(),
            "closing or running the item answers nothing"
        );
        assert!(
            todo.how
                .contains(&ask.answer_command(HookAskAnswer::AllowOnce)),
            "{}",
            todo.how
        );
        assert_eq!(
            todo.link.as_deref(),
            Some(format!("session:{session}").as_str())
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_operators_allow_is_delivered_and_covers_the_identical_call_once() {
        let (mut store, session) = store_with_session();
        let call = write("/repo/guarded.txt", "hi");
        store
            .hook_ask_resolve(session, &call, Uuid::from_u128(10), at(1), None)
            .unwrap();
        let answered = store
            .hook_ask_answer(
                &AnswerHookAskRequestV1 {
                    id: Uuid::from_u128(10),
                    answer: HookAskAnswer::AllowOnce,
                },
                at(2),
            )
            .unwrap();
        assert!(answered.changed && answered.delivered);
        let mail = store.list_operator_messages(session).unwrap();
        assert_eq!(mail.len(), 1);
        assert!(
            mail[0].content.starts_with("[rsi:hook_ask_allowed_once] "),
            "{}",
            mail[0].content
        );
        assert!(open_todos(&store).is_empty());

        for (new_id, other) in [
            (20, write("/repo/other.txt", "hi")),
            (21, write("/repo/guarded.txt", "changed")),
        ] {
            let verdict = store
                .hook_ask_resolve(session, &other, Uuid::from_u128(new_id), at(3), None)
                .unwrap();
            assert_eq!(verdict.behavior, HookAskBehavior::Deny, "{}", other.input);
        }
        let allowed = store
            .hook_ask_resolve(session, &call, Uuid::from_u128(12), at(4), None)
            .unwrap();
        assert_eq!(
            (allowed.behavior, allowed.message),
            (HookAskBehavior::Allow, None)
        );
        let spent = store
            .hook_ask_resolve(session, &call, Uuid::from_u128(13), at(5), None)
            .unwrap();
        assert_eq!(spent.behavior, HookAskBehavior::Deny);
        assert!(
            spent
                .message
                .unwrap()
                .starts_with("[rsi:hook_ask_unanswerable_headless] ")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn the_operators_deny_is_delivered_and_the_same_call_stays_denied() {
        let (mut store, session) = store_with_session();
        let call = write("/repo/guarded.txt", "hi");
        store
            .hook_ask_resolve(session, &call, Uuid::from_u128(10), at(1), Some(REASON))
            .unwrap();
        let request = AnswerHookAskRequestV1 {
            id: Uuid::from_u128(10),
            answer: HookAskAnswer::Deny,
        };
        let answered = store.hook_ask_answer(&request, at(2)).unwrap();
        assert!(answered.changed && answered.delivered);
        assert_eq!(answered.ask.state, HookAskState::Denied);
        let mail = store.list_operator_messages(session).unwrap();
        assert!(
            mail[0]
                .content
                .starts_with("[rsi:hook_ask_denied_by_operator] ")
        );
        assert!(
            mail[0]
                .content
                .contains(&format!("The hook said: {REASON}")),
            "{}",
            mail[0].content
        );
        assert!(open_todos(&store).is_empty());
        let replay = store.hook_ask_answer(&request, at(3)).unwrap();
        assert!(!replay.changed && !replay.delivered);
        assert_eq!(store.list_operator_messages(session).unwrap().len(), 1);

        let denied = store
            .hook_ask_resolve(session, &call, Uuid::from_u128(11), at(4), None)
            .unwrap();
        assert_eq!(denied.behavior, HookAskBehavior::Deny);
        let denial = denied.message.unwrap();
        assert!(denial.starts_with("[rsi:hook_ask_denied_by_operator] "));
        assert!(
            denial.contains(&format!("The hook said: {REASON}")),
            "{denial}"
        );
        let flipped = store.hook_ask_answer(
            &AnswerHookAskRequestV1 {
                id: Uuid::from_u128(10),
                answer: HookAskAnswer::AllowOnce,
            },
            at(5),
        );
        assert!(
            matches!(flipped, Err(DaemonError::InvalidParam(code)) if code == "hook_ask_not_pending")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_unreadable_book_fails_the_resolve_so_the_permission_tool_denies() {
        let (store, session) = store_with_session();
        store.set_daemon_setting(BOOK_KEY, "not json").unwrap();
        assert!(
            store
                .hook_ask_resolve(session, &write("/a", "b"), Uuid::from_u128(10), at(1), None)
                .is_err()
        );
    }

    fn add_session(store: &Store, n: u128, title: &str) -> Uuid {
        let mut session = test_session(Uuid::from_u128(n), std::path::PathBuf::from("/repo"));
        session.title = Some(title.into());
        store.insert_session(&session).expect("session");
        session.id
    }

    fn hook_items(store: &Store) -> Vec<rsi_common::operator_todos::OperatorTodoV1> {
        store
            .operator_todo_open(Some(TODO_SCOPE), 256)
            .expect("items")
    }

    fn pending(store: &Store) -> usize {
        store
            .hook_ask_list(&ListHookAsksRequestV1::default())
            .unwrap()
            .asks
            .len()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn asks_take_no_slot_of_the_operator_scope_and_show_one_item_per_session() {
        let (store, first) = store_with_session();
        let second = add_session(&store, 2, "Second worker");
        for n in 0..MAX_OPEN_PER_SESSION as u128 {
            let call = write(&format!("/repo/{n}.txt"), "x");
            store
                .hook_ask_resolve(first, &call, Uuid::from_u128(100 + n), at(1), None)
                .unwrap();
        }
        let refused = store
            .hook_ask_resolve(
                first,
                &write("/repo/more.txt", "x"),
                Uuid::from_u128(199),
                at(2),
                None,
            )
            .unwrap();
        assert!(
            refused
                .message
                .unwrap()
                .contains("this session already holds 8 unanswered approvals")
        );
        for n in 0..2_u128 {
            let call = write(&format!("/repo/second-{n}.txt"), "x");
            store
                .hook_ask_resolve(second, &call, Uuid::from_u128(200 + n), at(3), None)
                .unwrap();
        }
        assert_eq!(pending(&store), MAX_OPEN_PER_SESSION + 2);

        assert!(
            store
                .operator_todo_open(Some(OPERATOR_TODO_OPERATOR), 256)
                .unwrap()
                .is_empty(),
            "no ask is an item of the operator scope"
        );
        for n in 0..OPERATOR_TODO_MAX_OPEN_PER_SCOPE {
            store
                .operator_todo_system_notice(
                    &format!("notice-{n}"),
                    None,
                    "A real notice",
                    "Read it",
                    3,
                )
                .unwrap_or_else(|error| panic!("notice {n} must still fit: {error}"));
        }

        let items = hook_items(&store);
        assert_eq!(items.len(), 2, "one item per session");
        let of = |session: Uuid| {
            items
                .iter()
                .find(|item| item.link.as_deref() == Some(format!("session:{session}").as_str()))
                .expect("the session has its item")
        };
        assert_eq!(
            of(first).title,
            "Session Fix the guarded file waits for your answer to 8 permission prompts \
             (oldest: Write on /repo/0.txt)"
        );
        assert_eq!(
            of(second).title,
            "Session Second worker waits for your answer to 2 permission prompts \
             (oldest: Write on /repo/second-0.txt)"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn many_sessions_are_bounded_in_the_book_and_in_the_operators_list() {
        let store = Store::open_in_memory().expect("store");
        let sessions = MAX_OPEN_TOTAL as u128 + 6;
        let mut refused = 0;
        for n in 1..=sessions {
            let session = add_session(&store, n, &format!("Worker {n}"));
            let verdict = store
                .hook_ask_resolve(
                    session,
                    &write("/repo/a.txt", "x"),
                    Uuid::from_u128(1000 + n),
                    at(1),
                    None,
                )
                .unwrap();
            if verdict
                .message
                .unwrap()
                .contains("64 approvals of all sessions already wait for the operator")
            {
                refused += 1;
            }
        }
        assert_eq!(refused, 6);
        assert_eq!(pending(&store), MAX_OPEN_TOTAL);
        assert_eq!(hook_items(&store).len(), MAX_TODO_SESSIONS);
        assert!(
            store
                .operator_todo_open(Some(OPERATOR_TODO_OPERATOR), 256)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_answer_and_a_session_end_bring_the_one_item_in_line() {
        let (mut store, first) = store_with_session();
        let second = add_session(&store, 2, "Second worker");
        for (session, new_id, path) in [
            (first, 10, "/repo/a.txt"),
            (first, 11, "/repo/b.txt"),
            (second, 20, "/repo/c.txt"),
            (second, 21, "/repo/d.txt"),
        ] {
            store
                .hook_ask_resolve(
                    session,
                    &write(path, "x"),
                    Uuid::from_u128(new_id),
                    at(new_id as u32),
                    None,
                )
                .unwrap();
        }
        store
            .hook_ask_answer(
                &AnswerHookAskRequestV1 {
                    id: Uuid::from_u128(21),
                    answer: HookAskAnswer::AllowOnce,
                },
                at(30),
            )
            .unwrap();
        assert_eq!(hook_items(&store).len(), 2);

        store
            .hook_ask_answer(
                &AnswerHookAskRequestV1 {
                    id: Uuid::from_u128(10),
                    answer: HookAskAnswer::Deny,
                },
                at(31),
            )
            .unwrap();
        let items = hook_items(&store);
        assert_eq!(items.len(), 2, "still one item per session");
        assert!(
            items.iter().any(|item| item.title
                == "Session Fix the guarded file waits for your answer to 1 permission prompt \
                    (oldest: Write on /repo/b.txt)"),
            "{:?}",
            items.iter().map(|item| &item.title).collect::<Vec<_>>()
        );

        store
            .update_session_status(second, SessionStatus::Archived)
            .expect("the session ends");
        assert_eq!(store.hook_ask_retire_ended().unwrap(), 2);
        assert_eq!(store.hook_ask_retire_ended().unwrap(), 0);
        let left = store
            .hook_ask_list(&ListHookAsksRequestV1 {
                session_id: None,
                include_answered: true,
            })
            .unwrap()
            .asks;
        assert!(left.iter().all(|ask| ask.session_id == first), "{left:?}");
        let items = hook_items(&store);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].link.as_deref(),
            Some(format!("session:{first}").as_str())
        );
        let spent = store
            .hook_ask_resolve(
                second,
                &write("/repo/d.txt", "x"),
                Uuid::from_u128(40),
                at(40),
                None,
            )
            .unwrap();
        assert_eq!(
            spent.behavior,
            HookAskBehavior::Deny,
            "an allow given to a session that then ended is gone"
        );
    }
}
