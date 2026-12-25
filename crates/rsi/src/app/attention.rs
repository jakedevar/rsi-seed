//! The sessions the attention keys visit.
//!
//! Whether a session needs the operator is decided by one function,
//! `crate::types::session_needs_operator`, which the sections of the session
//! list and their counts ask too. This module only puts the sessions it names
//! in the order of the session list. Its readers are
//! `action_handler::navigation::navigate_attention` (`]a` and `[a`) and
//! `action_handler::navigation::jump_attention_n` (`<Space>1` to `<Space>9`),
//! which take the list as it is, so both walk the same sessions in the same
//! order.

use uuid::Uuid;

use crate::app::App;

/// The loaded sessions whose own state needs the operator, in the order of
/// `app.session_order`. A container that stands under NEEDS YOU only because
/// a descendant asks is not listed; the descendant is. A failed session is
/// not listed, and neither is a session that only a notice names: the notice
/// is reached through the top bar and the notification list.
pub fn attention_session_ids(app: &App) -> Vec<Uuid> {
    app.session_order
        .iter()
        .copied()
        .filter(|id| {
            app.sessions.get(id).is_some_and(|state| {
                crate::types::session_needs_operator(
                    &state.session,
                    app.startup_preserved_sessions.contains_key(id),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::app_test_helpers;
    use rsi_common::types::SessionStatus;

    /// `]a`/`[a` (`navigate_attention`) and `<Space>1..9` (`jump_attention_n`)
    /// both take this list with no change of their own, so its members and
    /// their order are those of both.
    #[test]
    fn predicate_matches_navigate_attention_inputs() {
        let mut app = app_test_helpers::with_session_list(6);
        let ids = app.filtered_session_order.clone();
        app.session_order = ids.clone();

        // id[0]: Running: not listed.
        if let Some(state) = app.sessions.get_mut(&ids[0]) {
            state.session.status = SessionStatus::Running;
        }
        // id[1]: Failed: not listed. A failed session is history.
        if let Some(state) = app.sessions.get_mut(&ids[1]) {
            state.session.status = SessionStatus::Failed;
        }
        // id[2]: WaitingApproval: listed.
        if let Some(state) = app.sessions.get_mut(&ids[2]) {
            state.session.status = SessionStatus::WaitingApproval;
        }
        // id[3]: a pending question: listed whatever its status.
        if let Some(state) = app.sessions.get_mut(&ids[3]) {
            state.session.pending_question = Some(rsi_common::types::PendingQuestion {
                questions: Vec::new(),
            });
        }
        // id[4]: Completed: not listed.
        if let Some(state) = app.sessions.get_mut(&ids[4]) {
            state.session.status = SessionStatus::Completed;
        }
        // id[5]: Completed and held for recovery: listed.
        if let Some(state) = app.sessions.get_mut(&ids[5]) {
            state.session.status = SessionStatus::Completed;
        }
        app.startup_preserved_sessions
            .insert(ids[5], "scope unproven".to_string());

        // A session that is not loaded and that only a High notice names, and
        // a High notice about the completed session: neither adds a member.
        let notice_only_id = Uuid::new_v4();
        for (id, session_id) in [(1, notice_only_id), (2, ids[4])] {
            app.notifications.push_back(crate::types::Notification {
                id,
                kind: crate::types::NotificationKind::OperationSuccess,
                message: "test".to_string(),
                priority: crate::types::NotificationPriority::High,
                created_at: std::time::Instant::now(),
                ttl: std::time::Duration::from_secs(5),
                session_id: Some(session_id),
                dismissed: false,
            });
        }

        let result = attention_session_ids(&app);

        assert_eq!(
            result,
            vec![ids[2], ids[3], ids[5]],
            "the sessions that need the operator themselves, in the order of the session list"
        );
        assert!(
            !result.contains(&ids[1]),
            "a failed session is under RECENT and is no session the keys visit"
        );
        assert!(
            !result.contains(&notice_only_id) && !result.contains(&ids[4]),
            "a High notice adds no session"
        );
    }
}
