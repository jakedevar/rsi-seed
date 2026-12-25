//! Shared development-only serialization for global theme state.
//!
//! `ui::theme` supplies the snapshot/restore functions for the single theme
//! implementation shared by base and dependent TUI tests.

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard};

static THEME_TEST_GUARD: Mutex<()> = Mutex::new(());

thread_local! {
    static THEME_TEST_SCOPE_DEPTH: Cell<usize> = const { Cell::new(0) };
}

fn scope_active() -> bool {
    THEME_TEST_SCOPE_DEPTH.with(|depth| depth.get() > 0)
}

/// Serialize rendering or App initialization with a pinned theme mutation.
/// A pinned scope may render/initialize on the same thread without relocking.
pub fn test_render_guard() -> Option<MutexGuard<'static, ()>> {
    (!scope_active()).then(|| {
        THEME_TEST_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    })
}

/// Restores the outermost snapshot before releasing the shared lock.
#[must_use = "the theme stays pinned only while the scope is held"]
pub struct PinnedThemeState<S> {
    lock: Option<MutexGuard<'static, ()>>,
    restore: Option<S>,
    restore_state: fn(S),
}

impl<S> Drop for PinnedThemeState<S> {
    fn drop(&mut self) {
        if let Some(snapshot) = self.restore.take() {
            (self.restore_state)(snapshot);
        }
        THEME_TEST_SCOPE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        drop(self.lock.take());
    }
}

/// Pin global state, snapshotting only once per thread's nested scope.
pub fn pin_theme_state<S>(
    snapshot: impl FnOnce() -> S,
    restore_state: fn(S),
) -> PinnedThemeState<S> {
    let nested = scope_active();
    let lock = test_render_guard();
    let restore = (!nested).then(snapshot);
    THEME_TEST_SCOPE_DEPTH.with(|depth| depth.set(depth.get() + 1));
    PinnedThemeState {
        lock,
        restore,
        restore_state,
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
            THEME_TEST_GUARD.try_lock(),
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
                    THEME_TEST_GUARD.try_lock(),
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
}
