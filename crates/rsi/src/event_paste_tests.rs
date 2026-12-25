use super::{EventClock, step_once_with_clock};
use crate::app::App;
use crate::clipboard::ClipboardContent;
use crate::types::Pane;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

struct SteppedClock(Instant);

impl EventClock for SteppedClock {
    fn now(&self) -> Instant {
        self.0
    }
}

fn one_image_clipboard(paste_dir: &Path) -> ClipboardContent {
    let path = paste_dir.join(format!("{}.png", Uuid::new_v4()));
    ClipboardContent::Image {
        reference: format!("@{} ", path.display()),
        path,
    }
}

struct Composer {
    app: App,
    session_id: Uuid,
    clock: SteppedClock,
}

impl Composer {
    fn with_an_image_on_the_clipboard() -> Self {
        let (mut app, session_id) = crate::app::app_test_helpers::with_session_detail();
        *app.focused_pane_mut().expect("focused pane") = Pane::SessionDetail { session_id };
        app.clipboard_reader = one_image_clipboard;
        Self {
            app,
            session_id,
            clock: SteppedClock(Instant::now()),
        }
    }

    async fn key(&mut self, after_ms: u64, kind: KeyEventKind, modifiers: KeyModifiers) {
        self.clock.0 += Duration::from_millis(after_ms);
        let key = KeyEvent::new_with_kind(KeyCode::Char('v'), modifiers, kind);
        step_once_with_clock(&mut self.app, key, &self.clock).await;
    }

    async fn ctrl_v(&mut self, after_ms: u64, kind: KeyEventKind) {
        self.key(after_ms, kind, KeyModifiers::CONTROL).await;
    }

    fn attached_images(&self) -> usize {
        self.app.sessions[&self.session_id]
            .input_bar
            .surface
            .attachments
            .len()
    }
}

#[tokio::test]
async fn a_ctrl_v_released_long_after_the_paste_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_held_ctrl_v_that_repeats_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(500, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Repeat).await;
    composer.ctrl_v(90, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn two_separate_ctrl_v_gestures_attach_two_images() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    composer.ctrl_v(400, KeyEventKind::Press).await;
    composer.ctrl_v(120, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn a_second_ctrl_v_queued_behind_a_slow_paste_still_attaches() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(0, KeyEventKind::Release).await;
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(0, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn lifting_ctrl_before_v_ends_the_gesture() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer
        .key(120, KeyEventKind::Release, KeyModifiers::NONE)
        .await;
    assert_eq!(composer.attached_images(), 1);

    composer.ctrl_v(400, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 2);
}

#[tokio::test]
async fn a_release_whose_press_the_terminal_kept_attaches_one_image() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer
        .key(
            0,
            KeyEventKind::Release,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
        .await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_kept_press_release_right_after_a_terminal_paste_adds_nothing() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.app.last_paste_instant = composer.clock.0;
    composer.ctrl_v(10, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 0);

    composer.ctrl_v(400, KeyEventKind::Release).await;
    assert_eq!(composer.attached_images(), 1);
}

#[tokio::test]
async fn a_terminal_without_release_events_attaches_one_image_per_separate_press() {
    let mut composer = Composer::with_an_image_on_the_clipboard();
    composer.ctrl_v(0, KeyEventKind::Press).await;
    composer.ctrl_v(10, KeyEventKind::Press).await;
    assert_eq!(composer.attached_images(), 1);

    composer.ctrl_v(400, KeyEventKind::Press).await;
    assert_eq!(composer.attached_images(), 2);
}
