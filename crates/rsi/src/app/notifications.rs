//! Notification system operations for App.

use super::App;

/// A watchdog restart newer than this is news even when no earlier healthy
/// sighting bounds it (a fresh TUI start has none).
const DAEMON_RESTART_NEWS_WINDOW: chrono::Duration = chrono::Duration::hours(1);

/// `5 min ago`, `3 h ago`, `10 d ago`: the age of a past instant.
pub(crate) fn age_ago(age: chrono::Duration) -> String {
    let secs = age.num_seconds().max(0);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86400 {
        format!("{} h ago", secs / 3600)
    } else {
        format!("{} d ago", secs / 86400)
    }
}

/// What the operator is looking at: the tab, the focused pane, the open
/// overlay's kind, the overlay stack's depth and the Settings tab. A notice
/// belongs to the screen it was raised on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScreenKey {
    tab: usize,
    pane: crate::types::PaneId,
    overlay: std::mem::Discriminant<crate::types::OverlayState>,
    stacked: usize,
    section: crate::settings_registry::SettingsSection,
}

/// The selected notice of the notification list when one row cannot show it
/// and the list draws it whole, on several rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NoticeBeingRead {
    pub(crate) id: u64,
    /// How many newer notices arrived while this one was selected. The list
    /// does not draw them until the selection moves, so the rows being read
    /// stay where they are.
    pub(crate) newer: usize,
    /// How many of those have since expired into the history, which the list
    /// shows below this notice. The list gives them no room there either
    /// until the selection moves, so the pop-up keeps its size.
    pub(crate) below: usize,
}

/// The notice the open notification list has selected, taken before an expiry
/// changes the order of the list.
struct SelectedNotice {
    id: u64,
    /// The newer notices the list holds back while this one is being read
    /// (`NoticeBeingRead::newer`), by id.
    held_back: Vec<u64>,
}

/// A one-line notice wider than this many cells is never replaced by the next
/// notice of its kind. 51 is the lane centred on a bar of 80 columns. A wider
/// notice may have been cut there with the pointer to the notification list,
/// which must then still hold it. A bar that has fewer cells for a notice
/// lowers the bound (`may_be_replaced`).
pub(crate) const LONG_NOTICE_CELLS: usize = 51;

/// Whether the next notice of its kind may take the place of `message`: not
/// when it is a report (a notice of several lines), and not when its one line
/// is wider than `LONG_NOTICE_CELLS` or than `room_in_the_bar`, the cells the
/// top bar's last draw had for a one-line notice (`App::notice_room_in_the_bar`;
/// the queue computes no layout). The notification list is the only place the
/// rest of such a notice can be read.
fn may_be_replaced(message: &str, room_in_the_bar: u16) -> bool {
    if crate::ui::report_lines(message).is_some() {
        return false;
    }
    let shown_whole = LONG_NOTICE_CELLS.min(usize::from(room_in_the_bar));
    crate::ui::navigator_layout::display_width(message) <= shown_whole
}

impl App {
    /// Tell the operator about the daemon's latest watchdog restart, once and
    /// with its age (#3485). The restart record never expires on the daemon, so
    /// without these rules every TUI start repeated an old crash as a red
    /// banner. It is high priority only when it happened after this TUI last
    /// read a healthy daemon, or within [`DAEMON_RESTART_NEWS_WINDOW`], and was
    /// not already announced; every other reading is a low-priority dated
    /// entry (notification browser, never the header). Records the sighting.
    pub(crate) fn announce_daemon_restart(
        &mut self,
        restart: Option<&rsi_common::rpc::DaemonRestartRecordV1>,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let last_seen = self.last_healthy_daemon_seen_at.replace(now);
        let Some(restart) = restart else {
            return;
        };
        let stamp = "%Y-%m-%d %H:%M UTC";
        let message = format!(
            "Daemon watchdog restarted {} ({}): {} (last healthy {})",
            age_ago(now - restart.observed_at),
            restart.observed_at.format(stamp),
            restart.failed_probes.join(", "),
            restart.last_healthy_at.format(stamp),
        );
        let is_news = now - restart.observed_at <= DAEMON_RESTART_NEWS_WINDOW
            || last_seen.is_some_and(|seen| restart.observed_at > seen);
        let already_announced = self.announced_daemon_restart == Some(restart.id);
        let priority = if is_news && !already_announced {
            self.announced_daemon_restart = Some(restart.id);
            crate::types::NotificationPriority::High
        } else {
            crate::types::NotificationPriority::Low
        };
        self.push_notification(
            crate::types::NotificationKind::Info,
            priority,
            message,
            None,
        );
    }

    /// Push a new notification onto the queue.
    /// Aggregates same-kind notifications for the same session within 500ms.
    pub fn push_notification(
        &mut self,
        kind: crate::types::NotificationKind,
        priority: crate::types::NotificationPriority,
        message: String,
        session_id: Option<uuid::Uuid>,
    ) {
        self.push_notification_at(self.clock.instant(), kind, priority, message, session_id);
    }

    /// [`App::push_notification`] at the instant `now`: every time the queue
    /// reads or writes for this notice is `now`. A notice of the same kind
    /// and session takes the place of the newest one when `now` is less than
    /// 500 ms after that one was raised or last counted; an instant before
    /// it counts as no time at all. Tests raise a notice at an instant they
    /// choose (#1380).
    pub(crate) fn push_notification_at(
        &mut self,
        now: std::time::Instant,
        kind: crate::types::NotificationKind,
        priority: crate::types::NotificationPriority,
        message: String,
        session_id: Option<uuid::Uuid>,
    ) {
        use std::time::Duration;

        let ttl = match priority {
            crate::types::NotificationPriority::Low => Duration::from_secs(5),
            crate::types::NotificationPriority::Medium => Duration::from_secs(5),
            crate::types::NotificationPriority::High => Duration::from_secs(10),
        };

        // Aggregation: if the most recent active notification has the same kind
        // and was created within 500ms, update its message with a count instead.
        // A report (a notice of several lines) and a long one-line notice are
        // never replaced this way (`may_be_replaced`).
        let room_in_the_bar = self.notice_room_in_the_bar.get();
        if let Some(last) = self.notifications.back_mut() {
            if last.kind == kind
                && last.session_id == session_id
                && !last.dismissed
                && now.saturating_duration_since(last.created_at) < Duration::from_millis(500)
                && may_be_replaced(&last.message, room_in_the_bar)
            {
                let count = if let Some(rest) = last.message.strip_prefix('(') {
                    rest.split(')')
                        .next()
                        .and_then(|n| n.parse::<u32>().ok())
                        .unwrap_or(1)
                } else {
                    1
                };
                last.message = format!("({}) {}", count + 1, message);
                last.created_at = now;
                return;
            }
        }

        let id = self.next_notification_id;
        self.next_notification_id += 1;

        self.keep_the_notice_being_read_selected();
        self.notifications.push_back(crate::types::Notification {
            id,
            kind,
            message: message.clone(),
            priority,
            created_at: now,
            ttl,
            session_id,
            dismissed: false,
        });
    }

    /// Called before a new notice takes the first place in the notification
    /// list: when the list is open on a notice it draws on more than one row
    /// (a report, which has several lines, or a one-line notice the list's
    /// last draw wrapped), move the selection down with it and count the new
    /// notice as one that arrived while it was being read. The notice stays
    /// selected, and the list keeps its rows where they are. Any other
    /// selection keeps its place in the list, as before.
    fn keep_the_notice_being_read_selected(&mut self) {
        let crate::types::OverlayState::NotificationBrowser { selected_index, .. } = &self.overlay
        else {
            return;
        };
        let Some(selected) = self
            .notifications
            .iter()
            .rev()
            .chain(self.notification_history.iter().rev())
            .nth(*selected_index)
        else {
            return;
        };
        let id = selected.id;
        let is_report = crate::ui::report_lines(&selected.message).is_some();
        let so_far = self
            .notice_being_read
            .as_ref()
            .filter(|read| read.id == id)
            .map(|read| (read.newer, read.below));
        if !is_report && so_far.is_none() {
            return;
        }
        let (newer_so_far, below) = so_far.unwrap_or((0, 0));
        let crate::types::OverlayState::NotificationBrowser { selected_index, .. } =
            &mut self.overlay
        else {
            return;
        };
        *selected_index += 1;
        self.notice_being_read = Some(NoticeBeingRead {
            id,
            newer: newer_so_far + 1,
            below,
        });
    }

    /// Push a medium-priority informational notification.
    pub fn notify(&mut self, message: impl Into<String>) {
        self.push_notification(
            crate::types::NotificationKind::Info,
            crate::types::NotificationPriority::Medium,
            message.into(),
            None,
        );
    }

    /// Push a medium-priority operation success notification.
    pub fn notify_success(&mut self, message: impl Into<String>) {
        self.push_notification(
            crate::types::NotificationKind::OperationSuccess,
            crate::types::NotificationPriority::Medium,
            message.into(),
            None,
        );
    }

    /// Push a high-priority error notification.
    pub fn notify_error(&mut self, message: impl Into<String>) {
        self.push_notification(
            crate::types::NotificationKind::OperationFailed,
            crate::types::NotificationPriority::High,
            message.into(),
            None,
        );
    }

    /// Show the message a vim surface's engine left (`E486: Pattern not
    /// found: x` as an error, `search hit BOTTOM, continuing at TOP` or a
    /// substitute count as information), as neovim shows it on its message
    /// line (#6673).
    pub fn notify_engine_message(&mut self, message: Option<String>) {
        match message {
            Some(m) if crate::input_surface::is_engine_error(&m) => self.notify_error(m),
            Some(m) => self.notify(m),
            None => {}
        }
    }

    fn screen_key(&self) -> ScreenKey {
        ScreenKey {
            tab: self.active_tab,
            pane: self.active_tab().focused_pane,
            overlay: std::mem::discriminant(&self.overlay),
            stacked: self.overlay_stack.len(),
            section: self.settings_state.section,
        }
    }

    /// Dismiss the notices of a screen the operator has left, so a toast about
    /// one screen does not stand over the next (#1380). Notices have a
    /// lifetime already (5 s, 10 s for a warning); this ends them when the
    /// screen changes first. A notice raised since the last render tick is kept:
    /// it may be the answer to the key that changed the screen. Dismissed
    /// notices move to the history. Returns whether one was dismissed.
    pub(crate) fn dismiss_notices_of_a_left_screen(&mut self) -> bool {
        let key = self.screen_key();
        let floor = std::mem::replace(&mut self.notice_floor, self.next_notification_id);
        let previous = self.notice_screen.replace(key.clone());
        if previous.is_none() || previous.as_ref() == Some(&key) {
            return false;
        }
        let mut dismissed = false;
        for notice in self.notifications.iter_mut() {
            if notice.id < floor && !notice.dismissed {
                notice.dismissed = true;
                dismissed = true;
            }
        }
        dismissed
    }

    /// Remove expired notifications, moving them to history.
    /// Called each render frame from the event loop.
    /// Prune expired notifications and report whether the visible transient
    /// footer notification changed (including disappearing entirely), or the
    /// open notification list has a notice in another place.
    pub fn expire_notifications(&mut self) -> bool {
        // The previous frame may still show a just-expired item, so compare
        // the queue's visible candidate before TTL pruning with the live one
        // after pruning rather than filtering the old candidate by TTL first.
        let now = self.clock.instant();
        let active_before = self.queued_transient_notification_id();
        let selected = self.selected_notice_of_the_open_list();
        let mut expired = Vec::new();
        self.notifications.retain(|n| {
            if n.dismissed || now.saturating_duration_since(n.created_at) >= n.ttl {
                expired.push(n.clone());
                false
            } else {
                true
            }
        });
        let expired_ids: Vec<u64> = expired.iter().map(|n| n.id).collect();

        for n in expired {
            self.notification_history.push(n);
        }

        // Cap history at 100 entries.
        if self.notification_history.len() > 100 {
            let excess = self.notification_history.len() - 100;
            self.notification_history.drain(..excess);
        }

        let list_changed = self.keep_the_selection_on_its_notice(selected, &expired_ids);
        active_before != self.queued_transient_notification_id() || list_changed
    }

    /// Every notice in the order the notification list shows them, newest
    /// first: the active ones, then the history.
    fn listed_notices(&self) -> impl Iterator<Item = &crate::types::Notification> {
        self.notifications
            .iter()
            .rev()
            .chain(self.notification_history.iter().rev())
    }

    /// The notice the open notification list has selected, as its draw takes
    /// it (an index past the end is the last notice).
    fn selected_notice_of_the_open_list(&self) -> Option<SelectedNotice> {
        let crate::types::OverlayState::NotificationBrowser { selected_index, .. } = &self.overlay
        else {
            return None;
        };
        let count = self.notifications.len() + self.notification_history.len();
        let index = (*selected_index).min(count.checked_sub(1)?);
        let id = self.listed_notices().nth(index)?.id;
        let held_back = self
            .notice_being_read
            .as_ref()
            .filter(|read| read.id == id)
            .map_or(0, |read| read.newer.min(index));
        Some(SelectedNotice {
            id,
            held_back: self
                .listed_notices()
                .take(held_back)
                .map(|notice| notice.id)
                .collect(),
        })
    }

    /// Called after an expiry moved notices into the history, with the notice
    /// the open notification list had selected before it: an expired notice
    /// leaves the active part for the top of the history, so an index would
    /// now name another notice. The selection goes with its notice, by id.
    /// A notice the history no longer holds (it keeps 100) gives the selection
    /// to its neighbour, the last notice of the list. Of the newer notices the
    /// list holds back while the selected one is being read, those that
    /// expired stand below it now: they are counted there, so the list gives
    /// them no room in either place and the rows being read stay where they
    /// are. Returns whether the open list has changed.
    fn keep_the_selection_on_its_notice(
        &mut self,
        selected: Option<SelectedNotice>,
        expired: &[u64],
    ) -> bool {
        let Some(selected) = selected else {
            return false;
        };
        if expired.is_empty() {
            return false;
        }
        let count = self.notifications.len() + self.notification_history.len();
        let place = self
            .listed_notices()
            .position(|notice| notice.id == selected.id);
        // An expired notice goes to the top of the history. That is below the
        // selected notice only while the selected one is still active. When
        // it is in the history, since before this expiry or by it, the
        // held-back ones that expired are still above it.
        let selected_still_active = place.is_some_and(|place| place < self.notifications.len());
        let went_below = match selected_still_active {
            true => selected
                .held_back
                .iter()
                .filter(|id| expired.contains(id))
                .count(),
            false => 0,
        };
        if let Some(read) = self
            .notice_being_read
            .as_mut()
            .filter(|read| read.id == selected.id)
        {
            read.newer = read.newer.saturating_sub(went_below);
            read.below += went_below;
        }
        let crate::types::OverlayState::NotificationBrowser {
            selected_index,
            scroll_offset,
        } = &mut self.overlay
        else {
            return false;
        };
        let Some(place) = place else {
            *selected_index = (*selected_index).min(count.saturating_sub(1));
            *scroll_offset = 0;
            return true;
        };
        *selected_index = place;
        true
    }

    pub fn active_transient_notification_id(&self) -> Option<u64> {
        self.active_transient_notification_at(self.clock.instant())
            .map(|n| n.id)
    }

    pub(crate) fn active_transient_notification_at(
        &self,
        now: std::time::Instant,
    ) -> Option<&crate::types::Notification> {
        self.notifications.iter().rev().find(|n| {
            !n.dismissed
                && now.saturating_duration_since(n.created_at) < n.ttl
                && n.priority >= crate::types::NotificationPriority::Medium
        })
    }

    fn queued_transient_notification_id(&self) -> Option<u64> {
        use crate::types::NotificationPriority;
        self.notifications.iter().rev().find_map(|notification| {
            (!notification.dismissed && notification.priority >= NotificationPriority::Medium)
                .then_some(notification.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::types::{NotificationKind, NotificationPriority};

    #[test]
    fn distinct_session_notifications_keep_distinct_navigation_targets() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Medium,
            "first".into(),
            Some(first),
        );
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Medium,
            "second".into(),
            Some(second),
        );

        assert_eq!(app.notifications.len(), 2);
        assert_eq!(app.notifications[0].session_id, Some(first));
        assert_eq!(app.notifications[1].session_id, Some(second));
    }

    #[test]
    fn expiry_reports_visible_replacement_and_removal_with_mixed_priorities() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let now = std::time::Instant::now();
        app.notifications.extend([
            crate::types::Notification {
                id: 1,
                kind: crate::types::NotificationKind::Info,
                message: "older medium".into(),
                priority: crate::types::NotificationPriority::Medium,
                created_at: now,
                ttl: std::time::Duration::from_secs(5),
                session_id: None,
                dismissed: false,
            },
            crate::types::Notification {
                id: 2,
                kind: crate::types::NotificationKind::Info,
                message: "low".into(),
                priority: crate::types::NotificationPriority::Low,
                created_at: now,
                ttl: std::time::Duration::from_secs(5),
                session_id: None,
                dismissed: false,
            },
            crate::types::Notification {
                id: 3,
                kind: crate::types::NotificationKind::OperationFailed,
                message: "new high".into(),
                priority: crate::types::NotificationPriority::High,
                created_at: now,
                ttl: std::time::Duration::from_secs(10),
                session_id: None,
                dismissed: false,
            },
        ]);
        let high_id = app.active_transient_notification_id();
        assert_eq!(high_id, Some(3));
        app.notifications
            .back_mut()
            .expect("high notification")
            .created_at -= std::time::Duration::from_secs(11);
        let changed = app.expire_notifications();
        let active_after = app.active_transient_notification_id();
        assert!(
            changed,
            "active before {high_id:?}, active after {active_after:?}"
        );
        assert_ne!(app.active_transient_notification_id(), high_id);
        assert!(app.active_transient_notification_id().is_some());

        for notification in &mut app.notifications {
            if notification.priority >= crate::types::NotificationPriority::Medium {
                notification.created_at -= std::time::Duration::from_secs(6);
            }
        }
        assert!(app.expire_notifications());
        assert_eq!(app.active_transient_notification_id(), None);
    }

    #[test]
    fn a_notice_does_not_stand_over_the_next_screen() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        assert!(
            !app.dismiss_notices_of_a_left_screen(),
            "the first tick only looks"
        );
        app.notify_error("Failed to list ~/.claude/skills: closed");
        assert!(
            !app.dismiss_notices_of_a_left_screen(),
            "the screen has not changed"
        );
        assert!(app.active_transient_notification_id().is_some());

        app.settings_state.section = crate::settings_registry::SettingsSection::ClaudeHooks;
        assert!(app.dismiss_notices_of_a_left_screen());
        assert_eq!(app.active_transient_notification_id(), None);
        assert!(app.expire_notifications() || app.notifications.is_empty());
        assert!(
            app.notification_history
                .iter()
                .any(|notice| notice.message.contains("Failed to list ~/.claude/skills")),
            "the dismissed notice is kept in the history"
        );
    }

    fn raise_error_at(app: &mut super::App, at: std::time::Instant, text: impl Into<String>) {
        app.push_notification_at(
            at,
            NotificationKind::OperationFailed,
            NotificationPriority::High,
            text.into(),
            None,
        );
    }

    #[test]
    fn a_report_is_not_replaced_by_the_next_notice_of_its_kind() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let one_instant = std::time::Instant::now();
        let report = "Emergency stop NOT confirmed: timed out\n\
                      Process exits: 1 alive, 0 unknown, 0 clear of 1 target";
        raise_error_at(&mut app, one_instant, report);
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/skills: closed",
        );
        assert_eq!(
            crate::app::app_test_helpers::notification_texts(&app),
            [report, "Failed to list ~/.claude/skills: closed"]
        );
        // One-line notices of one kind still replace one another.
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/hooks: closed",
        );
        assert_eq!(
            crate::app::app_test_helpers::notification_texts(&app),
            [report, "(2) Failed to list ~/.claude/hooks: closed"]
        );
    }

    #[test]
    fn a_long_one_line_notice_is_not_replaced_by_the_next_of_its_kind() {
        use crate::app::app_test_helpers::{notification_texts, with_session_list};
        let one_instant = std::time::Instant::now();
        let at_the_bound = "x".repeat(super::LONG_NOTICE_CELLS);
        let past_the_bound = "y".repeat(super::LONG_NOTICE_CELLS + 1);

        let mut app = with_session_list(0);
        raise_error_at(&mut app, one_instant, at_the_bound);
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/skills: closed",
        );
        assert_eq!(
            notification_texts(&app),
            ["(2) Failed to list ~/.claude/skills: closed"]
        );

        let mut app = with_session_list(0);
        raise_error_at(&mut app, one_instant, past_the_bound.clone());
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/skills: closed",
        );
        assert_eq!(
            notification_texts(&app),
            [
                past_the_bound.as_str(),
                "Failed to list ~/.claude/skills: closed"
            ]
        );
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/hooks: closed",
        );
        assert_eq!(
            notification_texts(&app),
            [
                past_the_bound.as_str(),
                "(2) Failed to list ~/.claude/hooks: closed"
            ]
        );

        raise_error_at(&mut app, one_instant, past_the_bound.clone());
        let counted = format!("(3) {past_the_bound}");
        assert_eq!(
            notification_texts(&app),
            [past_the_bound.as_str(), counted.as_str()]
        );
        raise_error_at(
            &mut app,
            one_instant,
            "Failed to list ~/.claude/skills: closed",
        );
        assert_eq!(app.notifications.len(), 3);
    }

    #[test]
    fn the_queue_takes_a_one_line_notice_for_read_whole_only_from_the_lists_draw() {
        use crate::types::OverlayState;
        let long = "z".repeat(200);
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify_error(long);
        let id = app.notifications.back().expect("the notice").id;
        app.overlay = OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 0,
        };

        app.notify_success("copied");
        assert!(matches!(
            app.overlay,
            OverlayState::NotificationBrowser {
                selected_index: 0,
                ..
            }
        ));
        assert_eq!(app.notice_being_read, None);

        app.overlay = OverlayState::NotificationBrowser {
            selected_index: 1,
            scroll_offset: 0,
        };
        app.notice_being_read = Some(super::NoticeBeingRead {
            id,
            newer: 0,
            below: 0,
        });
        app.notify("saved");
        app.notify_error("Failed to list ~/.claude/skills: closed");
        assert!(matches!(
            app.overlay,
            OverlayState::NotificationBrowser {
                selected_index: 3,
                ..
            }
        ));
        assert_eq!(
            app.notice_being_read,
            Some(super::NoticeBeingRead {
                id,
                newer: 2,
                below: 0
            })
        );

        app.overlay = OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 0,
        };
        app.notify_success("copied again");
        assert!(matches!(
            app.overlay,
            OverlayState::NotificationBrowser {
                selected_index: 0,
                ..
            }
        ));
    }

    #[test]
    fn a_newer_notice_does_not_take_the_selection_from_a_report_being_read() {
        use crate::types::OverlayState;
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify("saved");
        app.notify_error(
            "Emergency stop NOT confirmed: timed out\nsession 22222222 alive: running",
        );
        app.overlay = OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 3,
        };
        app.notify_success("copied");
        assert!(
            matches!(
                app.overlay,
                OverlayState::NotificationBrowser {
                    selected_index: 1,
                    scroll_offset: 3,
                }
            ),
            "the report moved down one place and is still the selected notice, at its row"
        );

        // A selected one-line notice keeps its place in the list, as before.
        app.overlay = OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 0,
        };
        app.notify("again");
        assert_eq!(app.notifications.len(), 4);
        assert!(matches!(
            app.overlay,
            OverlayState::NotificationBrowser {
                selected_index: 0,
                ..
            }
        ));
    }

    #[test]
    fn the_answer_to_the_key_that_changed_the_screen_is_kept() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        assert!(!app.dismiss_notices_of_a_left_screen());
        app.settings_state.section = crate::settings_registry::SettingsSection::ClaudeSkills;
        app.notify("opened on the new screen");
        assert!(!app.dismiss_notices_of_a_left_screen());
        assert!(app.active_transient_notification_id().is_some());
        assert!(
            !app.dismiss_notices_of_a_left_screen(),
            "and stays while the screen stays"
        );
    }

    const TWO_LINES: &str =
        "Emergency stop NOT confirmed: timed out\nsession 22222222 alive: running";
    const SKILLS_FAILED: &str = "Failed to list ~/.claude/skills: closed";

    /// The open list's selection: its index, and the text of the notice the
    /// list shows there.
    fn selection(app: &super::App) -> (usize, String) {
        let crate::types::OverlayState::NotificationBrowser { selected_index, .. } = app.overlay
        else {
            panic!("the notification list is open");
        };
        let notice = app
            .listed_notices()
            .nth(selected_index)
            .expect("the selection is on a notice");
        (selected_index, notice.message.clone())
    }

    fn open_the_list_on(app: &mut super::App, selected_index: usize) {
        app.overlay = crate::types::OverlayState::NotificationBrowser {
            selected_index,
            scroll_offset: 0,
        };
    }

    /// Make the active notice with this text `seconds` older than it is.
    fn outlive(app: &mut super::App, text: &str, seconds: u64) {
        let notice = app
            .notifications
            .iter_mut()
            .find(|notice| notice.message == text)
            .unwrap_or_else(|| panic!("{text:?} is an active notice"));
        notice.created_at -= std::time::Duration::from_secs(seconds);
    }

    #[test]
    fn the_held_back_notices_that_expire_are_counted_below_the_notice_being_read() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify_error(TWO_LINES);
        let id = app.notifications.back().expect("the report").id;
        open_the_list_on(&mut app, 0);
        // Two newer notices while the report is read: 5 s and 10 s.
        app.notify("saved");
        app.notify_error(SKILLS_FAILED);
        assert_eq!(selection(&app), (2, TWO_LINES.to_owned()));
        assert_eq!(
            app.notice_being_read,
            Some(super::NoticeBeingRead {
                id,
                newer: 2,
                below: 0
            })
        );
        assert!(
            !app.expire_notifications(),
            "nothing has expired, so nothing changed"
        );

        outlive(&mut app, "saved", 6);
        assert!(app.expire_notifications(), "the open list changed");
        assert_eq!(
            selection(&app),
            (1, TWO_LINES.to_owned()),
            "one notice left the place above the report"
        );
        assert_eq!(
            app.notice_being_read,
            Some(super::NoticeBeingRead {
                id,
                newer: 1,
                below: 1
            })
        );

        // The report and the other newer notice run out together: both are in
        // the history, the newer one still above the report.
        outlive(&mut app, TWO_LINES, 11);
        outlive(&mut app, SKILLS_FAILED, 11);
        assert!(app.expire_notifications());
        assert!(app.notifications.is_empty());
        assert_eq!(selection(&app), (1, TWO_LINES.to_owned()));
        assert_eq!(
            app.notice_being_read,
            Some(super::NoticeBeingRead {
                id,
                newer: 1,
                below: 1
            })
        );
    }

    #[test]
    fn a_notice_shown_above_that_expires_is_not_taken_for_one_held_back() {
        // Above the report: `saved` (5 s), which the list shows, and then a
        // newer one (10 s) that came while the report was read.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify_error(TWO_LINES);
        let id = app.notifications.back().expect("the report").id;
        app.notify("saved");
        open_the_list_on(&mut app, 1);
        app.notice_being_read = Some(super::NoticeBeingRead {
            id,
            newer: 0,
            below: 0,
        });
        app.notify_error(SKILLS_FAILED);
        assert_eq!(selection(&app), (2, TWO_LINES.to_owned()));

        outlive(&mut app, "saved", 6);
        assert!(app.expire_notifications());
        assert_eq!(selection(&app), (1, TWO_LINES.to_owned()));
        assert_eq!(
            app.notice_being_read,
            Some(super::NoticeBeingRead {
                id,
                newer: 1,
                below: 0
            }),
            "the notice held back is still above; the one that expired was shown"
        );
    }

    #[test]
    fn a_selected_notice_that_fits_its_row_is_followed_through_an_expiry_too() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify_error(SKILLS_FAILED);
        app.notify("saved");
        app.notify_success("copied");
        // Newest first: copied, saved, the failure. All three live on.
        open_the_list_on(&mut app, 2);
        assert_eq!(selection(&app), (2, SKILLS_FAILED.to_owned()));

        outlive(&mut app, "saved", 6);
        outlive(&mut app, "copied", 6);
        assert!(app.expire_notifications());
        assert_eq!(
            selection(&app),
            (0, SKILLS_FAILED.to_owned()),
            "both notices above it went to the history below"
        );
        assert_eq!(app.notice_being_read, None);

        // With the list closed an expiry reports only the top bar's change.
        app.overlay = crate::types::OverlayState::None;
        outlive(&mut app, SKILLS_FAILED, 11);
        assert!(app.expire_notifications(), "the top bar lost its notice");
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Low,
            "a low notice the top bar does not show".into(),
            None,
        );
        outlive(&mut app, "a low notice the top bar does not show", 6);
        assert!(!app.expire_notifications(), "nothing on the screen changed");
    }

    #[test]
    fn a_notice_the_history_drops_gives_the_selection_to_its_neighbour() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let now = std::time::Instant::now();
        app.notification_history
            .extend((0..100).map(|n| crate::types::Notification {
                id: n + 1,
                kind: NotificationKind::Info,
                message: format!("history {n}"),
                priority: NotificationPriority::Medium,
                created_at: now,
                ttl: std::time::Duration::from_secs(5),
                session_id: None,
                dismissed: true,
            }));
        app.next_notification_id = 101;
        app.notify("still active");
        // The last notice of the list is the oldest of the history.
        app.overlay = crate::types::OverlayState::NotificationBrowser {
            selected_index: 100,
            scroll_offset: 3,
        };
        assert_eq!(selection(&app), (100, "history 0".to_owned()));

        outlive(&mut app, "still active", 6);
        assert!(app.expire_notifications());
        assert_eq!(app.notification_history.len(), 100);
        assert_eq!(
            selection(&app),
            (99, "history 1".to_owned()),
            "the history dropped the selected notice; the one before it is selected"
        );
        assert!(
            matches!(
                app.overlay,
                crate::types::OverlayState::NotificationBrowser {
                    scroll_offset: 0,
                    ..
                }
            ),
            "and is read from its first row"
        );

        // A notice that stays is followed past the dropped one.
        open_the_list_on(&mut app, 0);
        assert_eq!(selection(&app), (0, "still active".to_owned()));
        app.notify("one more");
        assert_eq!(selection(&app), (0, "one more".to_owned()));
        outlive(&mut app, "one more", 6);
        assert!(app.expire_notifications());
        assert_eq!(selection(&app), (0, "one more".to_owned()));
    }

    #[test]
    fn a_held_back_notice_that_expires_above_a_report_in_the_history_stays_above_it() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify_error(TWO_LINES);
        let id = app.notifications.back().expect("the report").id;
        open_the_list_on(&mut app, 0);
        // The report runs out while it is selected: it is in the history.
        outlive(&mut app, TWO_LINES, 11);
        assert!(app.expire_notifications());
        assert!(app.notifications.is_empty());
        assert_eq!(selection(&app), (0, TWO_LINES.to_owned()));

        // A newer notice arrives while the report is read, and is held back.
        app.notify("saved");
        assert_eq!(selection(&app), (1, TWO_LINES.to_owned()));
        let one_newer_above = Some(super::NoticeBeingRead {
            id,
            newer: 1,
            below: 0,
        });
        assert_eq!(app.notice_being_read, one_newer_above);

        // It runs out and goes to the top of the history, which is still
        // above the report: nothing of what the list counts changes.
        outlive(&mut app, "saved", 6);
        assert!(app.expire_notifications());
        assert!(app.notifications.is_empty());
        let history: Vec<&str> = app
            .listed_notices()
            .map(|notice| notice.message.as_str())
            .collect();
        assert_eq!(history, ["saved", TWO_LINES]);
        assert_eq!(selection(&app), (1, TWO_LINES.to_owned()));
        assert_eq!(app.notice_being_read, one_newer_above);
    }

    #[test]
    fn a_short_notice_of_the_same_kind_and_session_replaces_the_newest_at_499_ms_and_not_at_500() {
        use crate::app::app_test_helpers::notification_texts;
        use std::time::{Duration, Instant};

        let raise = |app: &mut super::App, at: Instant, text: &str| {
            app.push_notification_at(
                at,
                NotificationKind::Info,
                NotificationPriority::Medium,
                text.to_owned(),
                None,
            );
        };
        let start = Instant::now();

        let mut app = crate::app::app_test_helpers::with_session_list(0);
        raise(&mut app, start, "first");
        raise(&mut app, start + Duration::from_millis(499), "second");
        assert_eq!(
            notification_texts(&app),
            ["(2) second"],
            "499 ms after the first, the second takes its place and is counted"
        );
        assert_eq!(
            app.notifications[0].created_at,
            start + Duration::from_millis(499),
            "the notice carries the instant it was last counted at"
        );

        let mut app = crate::app::app_test_helpers::with_session_list(0);
        raise(&mut app, start, "first");
        raise(&mut app, start + Duration::from_millis(500), "second");
        assert_eq!(
            notification_texts(&app),
            ["first", "second"],
            "500 ms after the first, both notices are in the queue"
        );
        assert_eq!(
            app.notifications[1].created_at,
            start + Duration::from_millis(500),
            "and the second carries the instant it was raised at"
        );
    }
}
