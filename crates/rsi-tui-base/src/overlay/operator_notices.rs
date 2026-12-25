//! Operator notices overlay state (#4228 slice 4): the escalation and report
//! rows and their selection. `rsi::overlay::operator_notices` re-exports it and
//! keeps the daemon calls and key handlers.

use chrono::{DateTime, Utc};
use rsi_common::manager_report::{operator_need, split_detail};
use rsi_common::manager_tier_routing::{
    ListOperatorEscalationsResultV1, ManagerTierEscalationHopV1, OperatorNoticeV1,
};
use uuid::Uuid;

pub const HINTS: &str = "j/k move · Enter read in full · r mark read · A mark all read · n older · a show read · R refresh · Esc close";
pub const DETAIL_HINTS: &str = "j/k scroll · l show/hide detail · r mark read · Esc back";

/// One row of the queue: an escalation or a top-of-chain report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeRow {
    Escalation(ManagerTierEscalationHopV1),
    Report(OperatorNoticeV1),
}

impl NoticeRow {
    pub fn source(&self) -> &str {
        match self {
            Self::Escalation(hop) => &hop.source_ref,
            Self::Report(notice) => &notice.source_ref,
        }
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        match self {
            Self::Escalation(hop) => hop.created_at,
            Self::Report(notice) => notice.created_at,
        }
    }

    /// The one-word state column: `unread`/`read` for a report,
    /// `open`/`ruled`/... for an escalation.
    pub fn state_label(&self) -> String {
        match self {
            Self::Escalation(hop) => hop.state.clone(),
            Self::Report(notice) if notice.state == "queued" => "unread".into(),
            Self::Report(_) => "read".into(),
        }
    }

    pub fn is_unread_report(&self) -> bool {
        matches!(self, Self::Report(notice) if notice.state == "queued")
    }

    pub fn first_line(&self) -> &str {
        let text = match self {
            Self::Escalation(hop) => &hop.reason,
            Self::Report(notice) => &notice.body,
        };
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
    }

    // #8678: a report whose second line names a need is flagged in the list.
    pub fn needs_operator(&self) -> bool {
        matches!(self, Self::Report(notice) if operator_need(&notice.body).is_some())
    }

    // #8678: the detail view opens with a report's `Detail:` part folded.
    pub fn shown_text(&self, unfolded: bool) -> String {
        if let Self::Report(notice) = self
            && !unfolded
            && let (head, Some(detail)) = split_detail(&notice.body)
        {
            let lines = detail.lines().count();
            let plural = if lines == 1 { "" } else { "s" };
            let folded = format!("{head}\n\n▸ Detail: {lines} line{plural} (l shows it)");
            return report_text(notice, &folded);
        }
        self.detail_text()
    }

    /// The full text shown by the detail view.
    pub fn detail_text(&self) -> String {
        match self {
            Self::Report(notice) => report_text(notice, notice.body.trim_end()),
            Self::Escalation(hop) => {
                let ruling = hop.ruling.as_deref().map_or_else(
                    || {
                        format!(
                            "Rule it with: :manager escalations rule {} <text>",
                            &hop.hop_id.to_string()[..8]
                        )
                    },
                    |ruling| format!("Ruling: {}", ruling.trim_end()),
                );
                format!(
                    "Escalation from {} (hop {}, {})\n{} · project {}\n\n{}\n\n{}",
                    hop.source_ref,
                    hop.hop,
                    hop.state,
                    hop.created_at.format("%Y-%m-%d %H:%M:%S UTC"),
                    &hop.project_id.to_string()[..8],
                    hop.reason.trim_end(),
                    ruling
                )
            }
        }
    }
}

fn report_text(notice: &OperatorNoticeV1, body: &str) -> String {
    format!(
        "Report from {}\n{} · {}\n\n{body}",
        notice.source_ref,
        notice.created_at.format("%Y-%m-%d %H:%M:%S UTC"),
        if notice.state == "queued" {
            "unread"
        } else {
            "read"
        },
    )
}

#[derive(Debug, Default)]
pub struct OperatorNoticesState {
    /// Escalations first, then reports; each group newest first.
    pub rows: Vec<NoticeRow>,
    pub selected: usize,
    /// Also list read reports and ruled or retired escalations.
    pub show_closed: bool,
    /// The selected row is open in full.
    pub detail: bool,
    pub detail_scroll: usize,
    pub detail_unfolded: bool,
    /// `A` was pressed: waiting for `y` before marking every report read.
    pub confirm_all: bool,
    /// Failed or uncertain tier mail the queue also holds (`:manager
    /// escalations undelivered` pages it).
    pub undelivered: usize,
    /// #8743: every unread notice the operator holds, not just this page.
    pub unread_total: usize,
    /// #8743: the cursor for the next older page of notices; `n` sends it back to the daemon.
    pub next_notices_after: Option<String>,
    /// The outcome of the last action.
    pub status: Option<String>,
    pub error: Option<String>,
    /// Rows drawn last frame; written by the renderer for page-sized scroll.
    pub viewport: std::cell::Cell<usize>,
}

impl OperatorNoticesState {
    pub fn install(&mut self, queue: ListOperatorEscalationsResultV1) {
        let selected_key = self.selected_row().map(row_key);
        self.rows = queue
            .escalations
            .into_iter()
            .map(NoticeRow::Escalation)
            .chain(queue.notices.into_iter().map(NoticeRow::Report))
            .collect();
        self.undelivered = queue.undelivered.len();
        self.unread_total = usize::try_from(queue.unread_notices_total).unwrap_or(usize::MAX);
        self.next_notices_after = queue.next_notices_after;
        self.selected = selected_key
            .and_then(|key| self.rows.iter().position(|row| row_key(row) == key))
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
        self.error = None;
    }

    /// #8743: append the next older page of notices and keep its cursor, so a milestone behind a newer backlog stays listed.
    pub fn append(&mut self, queue: ListOperatorEscalationsResultV1) -> usize {
        let known: Vec<Uuid> = self.rows.iter().map(row_key).collect();
        let added: Vec<NoticeRow> = queue
            .notices
            .into_iter()
            .map(NoticeRow::Report)
            .filter(|row| !known.contains(&row_key(row)))
            .collect();
        let count = added.len();
        self.rows.extend(added);
        self.unread_total = usize::try_from(queue.unread_notices_total).unwrap_or(usize::MAX);
        self.next_notices_after = queue.next_notices_after;
        self.error = None;
        count
    }

    pub fn selected_row(&self) -> Option<&NoticeRow> {
        self.rows.get(self.selected)
    }

    pub fn unread_reports(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| row.is_unread_report())
            .count()
    }

    /// #8743: the unread backlog, which can exceed the page of rows held.
    pub fn unread_count(&self) -> usize {
        self.unread_reports().max(self.unread_total)
    }

    pub fn open_escalations(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row, NoticeRow::Escalation(hop) if hop.state == "open"))
            .count()
    }
}

fn row_key(row: &NoticeRow) -> Uuid {
    match row {
        NoticeRow::Escalation(hop) => hop.hop_id,
        NoticeRow::Report(notice) => notice.message_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::manager_tier_routing::UndeliveredTierMailV1;

    fn report(id: u128, body: &str, state: &str) -> OperatorNoticeV1 {
        OperatorNoticeV1 {
            message_id: Uuid::from_u128(id),
            source_ref: "portfolio:global".into(),
            source_session_id: None,
            project_id: None,
            body: body.into(),
            state: state.into(),
            created_at: "2026-10-25T12:34:56Z".parse().unwrap(),
        }
    }

    fn hop(id: u128, state: &str) -> ManagerTierEscalationHopV1 {
        let created_at = "2026-10-25T01:02:03Z".parse().unwrap();
        ManagerTierEscalationHopV1 {
            hop_id: Uuid::from_u128(id),
            escalation_id: Uuid::from_u128(100),
            project_id: "12345678-0000-0000-0000-000000000001".parse().unwrap(),
            subject_id: Uuid::from_u128(101),
            reason: "\n  Needs a ruling.\nSecond line.  \n".into(),
            hop: 2,
            source_ref: "project:alpha".into(),
            target_ref: "operator".into(),
            target_session_id: None,
            target_grant_version: None,
            state: state.into(),
            ruling: None,
            created_at,
            updated_at: created_at,
        }
    }

    fn queue(
        escalations: Vec<ManagerTierEscalationHopV1>,
        notices: Vec<OperatorNoticeV1>,
    ) -> ListOperatorEscalationsResultV1 {
        ListOperatorEscalationsResultV1 {
            escalations,
            notices,
            ..Default::default()
        }
    }

    #[test]
    fn install_preserves_report_and_escalation_selection_by_key() {
        let keep_report = report(1, "Selected report.", "queued");
        let keep_hop = hop(2, "open");
        let mut state = OperatorNoticesState::default();
        state.install(queue(vec![keep_hop.clone()], vec![keep_report.clone()]));
        state.selected = 1;
        // Changed text and position still identify the same notice.
        let mut updated = keep_report.clone();
        updated.body = "Updated report.".into();
        state.install(queue(vec![], vec![updated]));
        assert_eq!(state.selected, 0);
        assert_eq!(
            state.selected_row().map(row_key),
            Some(keep_report.message_id)
        );
        assert_eq!(
            state.selected_row().map(NoticeRow::first_line),
            Some("Updated report.")
        );

        state.install(queue(vec![hop(3, "open"), keep_hop.clone()], vec![]));
        state.selected = 1;
        let mut updated = keep_hop.clone();
        updated.state = "ruled".into();
        state.install(queue(vec![updated, hop(3, "open")], vec![keep_report]));
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_row().map(row_key), Some(keep_hop.hop_id));
        assert_eq!(state.selected_row().unwrap().state_label(), "ruled");
    }

    #[test]
    fn install_keeps_fallback_index_then_clamps_and_handles_empty_queue() {
        let mut state = OperatorNoticesState::default();
        state.install(queue(
            vec![],
            vec![report(1, "One.", "queued"), report(2, "Two.", "queued")],
        ));
        state.selected = 1;
        state.install(queue(
            vec![],
            vec![report(3, "Three.", "queued"), report(4, "Four.", "queued")],
        ));
        assert_eq!(state.selected, 1);
        assert_eq!(
            state.selected_row().map(NoticeRow::first_line),
            Some("Four.")
        );
        state.selected = usize::MAX;
        assert!(state.selected_row().is_none());
        state.install(queue(vec![], vec![report(3, "Three.", "queued")]));
        assert_eq!(state.selected, 0);
        assert_eq!(
            state.selected_row().map(NoticeRow::first_line),
            Some("Three.")
        );
        state.install(queue(vec![], vec![]));
        assert_eq!(state.selected, 0);
        assert!(state.selected_row().is_none());
        assert_eq!(state.unread_reports(), 0);
        assert_eq!(state.open_escalations(), 0);
    }

    #[test]
    fn the_title_count_reports_the_whole_unread_backlog_8743() {
        let mut page = queue(
            vec![],
            vec![report(1, "One.", "queued"), report(2, "Two.", "queued")],
        );
        page.unread_notices_total = 300;
        let mut state = OperatorNoticesState::default();
        state.install(page);
        assert_eq!(state.unread_reports(), 2);
        assert_eq!(state.unread_count(), 300);

        let mut next = queue(vec![], vec![report(1, "One.", "queued")]);
        next.unread_notices_total = 1;
        state.install(next);
        assert_eq!(state.unread_count(), 1);
    }

    #[test]
    fn paging_the_cursor_reaches_a_milestone_behind_a_newer_backlog_8743() {
        let mut first = queue(vec![], vec![report(1, "Routine report.", "queued")]);
        first.next_notices_after = Some("2026-10-25T00:00:00.000000000Z|abc".into());
        first.unread_notices_total = 2;
        let mut state = OperatorNoticesState::default();
        state.install(first);
        assert_eq!(
            state.next_notices_after.as_deref(),
            Some("2026-10-25T00:00:00.000000000Z|abc")
        );

        let milestone = report(2, "Milestone: release shipped.", "queued");
        let mut second = queue(vec![], vec![milestone.clone()]);
        second.unread_notices_total = 2;
        assert_eq!(state.append(second), 1);
        assert_eq!(state.next_notices_after, None);
        assert_eq!(state.rows.len(), 2);
        assert_eq!(state.unread_count(), 2);

        state.selected = 1;
        let row = state.selected_row().expect("the older milestone row");
        assert_eq!(row.first_line(), "Milestone: release shipped.");
        assert!(
            row.detail_text().contains("Milestone: release shipped."),
            "the milestone report opens in full"
        );

        // #8743: a repeated page adds no duplicate row.
        let mut again = queue(vec![], vec![milestone]);
        again.unread_notices_total = 2;
        assert_eq!(state.append(again), 0);
        assert_eq!(state.rows.len(), 2);
        assert_eq!(state.next_notices_after, None);
    }

    #[test]
    fn install_preserves_presentation_state_clears_error_and_updates_mail_count() {
        let mut state = OperatorNoticesState {
            show_closed: true,
            detail: true,
            detail_scroll: 7,
            confirm_all: true,
            status: Some("Last action.".into()),
            error: Some("Refresh failed.".into()),
            viewport: std::cell::Cell::new(9),
            ..Default::default()
        };
        let mail = UndeliveredTierMailV1 {
            message_id: Uuid::from_u128(1),
            role: String::new(),
            kind: "report".into(),
            source_ref: "project:alpha".into(),
            target_ref: "operator".into(),
            source_session_id: None,
            target_session_id: None,
            project_id: None,
            body: "Delivery failed.".into(),
            state: "failed".into(),
            settle_reason: "session ended".into(),
            settled_at: "2026-10-25T12:34:56Z".parse().unwrap(),
            needs_attention: false,
        };
        let mut incoming = queue(vec![], vec![]);
        incoming.undelivered = vec![mail.clone(), mail];
        incoming.next_undelivered_after = Some("older-mail".into());
        state.install(incoming);
        assert_eq!(state.undelivered, 2);
        assert!(state.error.is_none());
        assert!(state.show_closed && state.detail && state.confirm_all);
        assert_eq!(state.detail_scroll, 7);
        assert_eq!(state.viewport.get(), 9);
        assert_eq!(state.status.as_deref(), Some("Last action."));
        state.install(queue(vec![], vec![]));
        assert_eq!(state.undelivered, 0);
    }

    #[test]
    fn install_retains_queue_order_and_counts_only_open_and_queued_rows() {
        let mut state = OperatorNoticesState::default();
        state.install(queue(
            vec![hop(1, "ruled"), hop(2, "open"), hop(3, "retired")],
            vec![
                report(4, "Read.", "delivered"),
                report(5, "Unread.", "queued"),
            ],
        ));
        assert_eq!(
            state.rows.iter().map(row_key).collect::<Vec<_>>(),
            (1..=5).map(Uuid::from_u128).collect::<Vec<_>>()
        );
        assert!(matches!(state.rows[0], NoticeRow::Escalation(_)));
        assert!(matches!(state.rows[3], NoticeRow::Report(_)));
        assert_eq!(state.open_escalations(), 1);
        assert_eq!(state.unread_reports(), 1);
    }

    #[test]
    fn report_labels_preview_timestamp_and_detail_preserve_text() {
        let report = report(1, "\n  Headline.\nSecond line.  \n", "queued");
        let row = NoticeRow::Report(report.clone());
        assert_eq!(row.source(), "portfolio:global");
        assert_eq!(row.created_at(), report.created_at);
        assert_eq!(row.state_label(), "unread");
        assert!(row.is_unread_report());
        assert_eq!(row.first_line(), "Headline.");
        assert_eq!(
            row.detail_text(),
            "Report from portfolio:global\n2026-10-25 12:34:56 UTC · unread\n\n\n  Headline.\nSecond line."
        );
        let read = NoticeRow::Report(OperatorNoticeV1 {
            state: "delivered".into(),
            ..report
        });
        assert_eq!(read.state_label(), "read");
        assert!(!read.is_unread_report());
        assert!(
            read.detail_text()
                .contains("2026-10-25 12:34:56 UTC · read")
        );
        assert_eq!(
            NoticeRow::Report(self::report(2, " \n\t\n", "queued")).first_line(),
            ""
        );
    }

    #[test]
    fn escalation_details_include_ruling_or_command_and_original_timestamp() {
        let escalation = hop(1, "open");
        let row = NoticeRow::Escalation(escalation.clone());
        assert_eq!(row.source(), "project:alpha");
        assert_eq!(row.created_at(), escalation.created_at);
        assert_eq!(row.state_label(), "open");
        assert!(!row.is_unread_report());
        assert_eq!(row.first_line(), "Needs a ruling.");
        assert_eq!(
            row.detail_text(),
            "Escalation from project:alpha (hop 2, open)\n2026-10-25 01:02:03 UTC · project 12345678\n\n\n  Needs a ruling.\nSecond line.\n\nRule it with: :manager escalations rule 00000000 <text>"
        );
        let ruled = NoticeRow::Escalation(ManagerTierEscalationHopV1 {
            state: "ruled".into(),
            ruling: Some("Proceed.  \n".into()),
            ..escalation
        });
        assert_eq!(ruled.state_label(), "ruled");
        assert!(ruled.detail_text().ends_with("Ruling: Proceed."));
    }

    #[test]
    fn a_report_folds_its_detail_and_flags_a_named_operator_need_8678() {
        let row = NoticeRow::Report(report(
            1,
            "Blocked on the main push.\nOperator: authorize the push\nNext:\n- push main\nDetail:\nsha 0123456\ngate log",
            "queued",
        ));
        assert_eq!(row.first_line(), "Blocked on the main push.");
        assert!(row.needs_operator());
        let folded = row.shown_text(false);
        assert!(
            folded.ends_with("- push main\n\n▸ Detail: 2 lines (l shows it)"),
            "{folded}"
        );
        assert_eq!(row.shown_text(true), row.detail_text());
        assert!(row.detail_text().ends_with("sha 0123456\ngate log"));

        let quiet = NoticeRow::Report(report(2, "Landed #12.\nOperator: none", "queued"));
        assert!(!quiet.needs_operator());
        assert_eq!(quiet.shown_text(false), quiet.detail_text());
        assert!(!NoticeRow::Escalation(hop(1, "open")).needs_operator());
    }

    #[test]
    fn hints_name_navigation_read_confirmation_refresh_and_back_keys() {
        assert_eq!(
            HINTS,
            "j/k move · Enter read in full · r mark read · A mark all read · n older · a show read · R refresh · Esc close"
        );
        assert_eq!(
            DETAIL_HINTS,
            "j/k scroll · l show/hide detail · r mark read · Esc back"
        );
    }

    #[test]
    fn an_empty_queue_has_no_selection_and_no_counts() {
        let mut state = OperatorNoticesState::default();
        state.install(ListOperatorEscalationsResultV1::default());
        assert!(state.selected_row().is_none());
        assert_eq!(state.unread_reports(), 0);
        assert_eq!(state.open_escalations(), 0);
        assert_eq!(state.undelivered, 0);
    }
}
