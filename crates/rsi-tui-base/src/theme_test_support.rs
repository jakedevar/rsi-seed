//! Shared development-only serialization for global theme state.
//!
//! `ui::theme` supplies the snapshot/restore functions for the single theme
//! implementation shared by base and dependent TUI tests.

use std::cell::Cell;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

static THEME_TEST_GUARD: RwLock<()> = RwLock::new(());

thread_local! {
    static THEME_TEST_WRITE_DEPTH: Cell<usize> = const { Cell::new(0) };
    static THEME_TEST_READ_DEPTH: Cell<usize> = const { Cell::new(0) };
}

fn write_scope_active() -> bool {
    THEME_TEST_WRITE_DEPTH.with(|depth| depth.get() > 0)
}

fn read_scope_active() -> bool {
    THEME_TEST_READ_DEPTH.with(|depth| depth.get() > 0)
}

/// Shared read guard excluding concurrent pinned theme mutations while
/// allowing non-mutating theme readers to run in parallel.
#[must_use = "the theme read guard stays held only while the guard lives"]
pub struct ThemeReadGuard {
    lock: Option<RwLockReadGuard<'static, ()>>,
}

impl Drop for ThemeReadGuard {
    fn drop(&mut self) {
        THEME_TEST_READ_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        drop(self.lock.take());
    }
}

/// Exclusive write guard excluding concurrent theme readers and writers.
#[must_use = "the theme write guard stays held only while the guard lives"]
pub struct ThemeWriteGuard {
    lock: Option<RwLockWriteGuard<'static, ()>>,
}

impl Drop for ThemeWriteGuard {
    fn drop(&mut self) {
        THEME_TEST_WRITE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        drop(self.lock.take());
    }
}

/// Serialize theme reads and rendering against a pinned theme mutation.
///
/// A pinned scope or an enclosing read guard on the same thread returns `None`
/// without relocking (avoiding recursive `RwLock::read` deadlock under
/// writer-preferring locks).
#[must_use]
pub fn test_render_guard() -> Option<ThemeReadGuard> {
    (!write_scope_active() && !read_scope_active()).then(|| {
        let lock = THEME_TEST_GUARD
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        THEME_TEST_READ_DEPTH.with(|depth| depth.set(depth.get() + 1));
        ThemeReadGuard { lock: Some(lock) }
    })
}

/// Serialize global theme writes (such as App initialization) against pinned
/// scopes and concurrent readers.
///
/// A pinned scope on the same thread may write without relocking.
#[must_use]
pub fn test_write_guard() -> Option<ThemeWriteGuard> {
    (!write_scope_active()).then(|| {
        debug_assert!(
            !read_scope_active(),
            "cannot acquire a theme write guard while holding a theme read guard on the same thread"
        );
        let lock = THEME_TEST_GUARD
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        THEME_TEST_WRITE_DEPTH.with(|depth| depth.set(depth.get() + 1));
        ThemeWriteGuard { lock: Some(lock) }
    })
}

/// Restores the outermost snapshot before releasing the shared lock.
#[must_use = "the theme stays pinned only while the scope is held"]
pub struct PinnedThemeState<S> {
    lock: Option<ThemeWriteGuard>,
    restore: Option<S>,
    restore_state: fn(S),
    nested: bool,
}

impl<S> Drop for PinnedThemeState<S> {
    fn drop(&mut self) {
        if let Some(snapshot) = self.restore.take() {
            (self.restore_state)(snapshot);
        }
        if self.nested {
            THEME_TEST_WRITE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
        drop(self.lock.take());
    }
}

/// Pin global state, snapshotting only once per thread's nested scope.
pub fn pin_theme_state<S>(
    snapshot: impl FnOnce() -> S,
    restore_state: fn(S),
) -> PinnedThemeState<S> {
    let nested = write_scope_active();
    let lock = test_write_guard();
    if nested {
        THEME_TEST_WRITE_DEPTH.with(|depth| depth.set(depth.get() + 1));
    }
    let restore = (!nested).then(snapshot);
    PinnedThemeState {
        lock,
        restore,
        restore_state,
        nested,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static STATE: AtomicUsize = AtomicUsize::new(7);

    fn snapshot() -> usize {
        STATE.load(Ordering::SeqCst)
    }
    fn restore(value: usize) {
        STATE.store(value, Ordering::SeqCst);
    }

    #[test]
    fn nested_scopes_restore_outer_state_and_allow_rendering() {
        let outer = pin_theme_state(snapshot, restore);
        let original = snapshot();
        STATE.store(19, Ordering::SeqCst);
        let inner = pin_theme_state(|| panic!("nested scopes must not snapshot"), restore);
        assert!(test_render_guard().is_none());
        drop(inner);
        assert_eq!(snapshot(), 19);
        assert!(matches!(
            THEME_TEST_GUARD.try_write(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        assert!(matches!(
            THEME_TEST_GUARD.try_read(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        drop(outer);
        let _render = test_render_guard().unwrap();
        assert_eq!(snapshot(), original);
    }

    #[test]
    fn unwind_restores_state_and_poisoned_lock_is_reusable() {
        let result = std::panic::catch_unwind(|| {
            let _scope = pin_theme_state(snapshot, restore);
            STATE.store(42, Ordering::SeqCst);
            panic!("fixture unwind");
        });
        assert!(result.is_err());
        let _scope = pin_theme_state(snapshot, restore);
        assert_eq!(snapshot(), 7);
    }

    #[test]
    fn pinned_scope_excludes_other_threads_until_restored() {
        let scope = pin_theme_state(snapshot, restore);
        STATE.store(23, Ordering::SeqCst);
        std::thread::scope(|threads| {
            let (send, recv) = std::sync::mpsc::channel();
            let thread = threads.spawn(move || {
                assert!(matches!(
                    THEME_TEST_GUARD.try_read(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                assert!(matches!(
                    THEME_TEST_GUARD.try_write(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                send.send(()).unwrap();
                let _render = test_render_guard().unwrap();
                assert_eq!(snapshot(), 7);
            });
            recv.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            drop(scope);
            thread.join().unwrap();
        });
    }

    #[test]
    fn nested_reads_do_not_deadlock_behind_a_waiting_writer() {
        let outer = test_render_guard().unwrap();
        assert!(test_render_guard().is_none());
        std::thread::scope(|threads| {
            // Even with a writer queued behind the active read guard, a nested
            // read on the same thread must return `None` instead of blocking.
            let (writer_started_tx, writer_started_rx) = std::sync::mpsc::channel();
            let writer = threads.spawn(move || {
                writer_started_tx.send(()).unwrap();
                let _scope = pin_theme_state(snapshot, restore);
            });
            writer_started_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(test_render_guard().is_none());

            drop(outer);
            writer.join().unwrap();
        });
    }
}
