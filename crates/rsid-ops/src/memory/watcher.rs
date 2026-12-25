use crate::error::Result;
use crate::memory::worker::MemoryHandle;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Directories to ignore when watching for memory file changes.
const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    ".pnpm-store",
    ".venv",
    "venv",
    ".tox",
    "__pycache__",
];

/// File watcher for the memory directory. Uses the `notify` crate to watch
/// for file changes, debounces events, and sends `SyncNow` commands to the
/// memory worker.
pub struct MemoryFileWatcher {
    /// The underlying notify watcher. Dropping this stops file watching.
    _watcher: RecommendedWatcher,
    /// Handle to the debounce task. Dropping this cancels debouncing.
    _debounce_task: JoinHandle<()>,
    /// Sender to signal the debounce task to stop.
    stop_tx: mpsc::Sender<()>,
}

impl MemoryFileWatcher {
    /// Create a new file watcher that watches `memory_dir` for changes.
    ///
    /// File system events are debounced for `debounce_ms` milliseconds.
    /// After the debounce window, a `SyncNow` command is sent to the
    /// memory worker via the provided `handle`.
    pub fn new(memory_dir: PathBuf, debounce_ms: u64, handle: MemoryHandle) -> Result<Self> {
        Self::new_observed(memory_dir, debounce_ms, handle, |_, _| {})
    }

    fn new_observed(
        memory_dir: PathBuf,
        debounce_ms: u64,
        handle: MemoryHandle,
        observe: impl Fn(&Event, bool) + Send + 'static,
    ) -> Result<Self> {
        let (raw_tx, raw_rx) = mpsc::channel::<()>(16);
        let (stop_tx, stop_rx) = mpsc::channel::<()>(1);

        // Create the notify watcher
        let event_tx = raw_tx.clone();
        let root = normalized_watch_root(&memory_dir);
        let watch_root = root.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<Event>| match res {
                Ok(event) => {
                    let accepted = should_process_event(&event, &watch_root);
                    observe(&event, accepted);
                    if accepted {
                        let _ = event_tx.try_send(());
                    }
                }
                Err(e) => {
                    warn!("memory file watcher error: {e}");
                }
            })
            .map_err(|e| {
                crate::error::DaemonError::InvalidParam(format!(
                    "failed to create file watcher: {e}"
                ))
            })?;

        // Watch the memory subdirectory recursively
        if root.exists() {
            watcher
                .watch(&root, RecursiveMode::Recursive)
                .map_err(|e| {
                    crate::error::DaemonError::InvalidParam(format!(
                        "failed to watch {}: {e}",
                        root.display()
                    ))
                })?;
        } else if let Some(parent) = root.parent() {
            // If the directory doesn't exist yet, watch the parent for its creation.
            let _ = watcher.watch(parent, RecursiveMode::NonRecursive);
        }

        // Spawn the debounce task
        let debounce_task = tokio::spawn(debounce_loop(
            raw_rx,
            stop_rx,
            handle,
            Duration::from_millis(debounce_ms),
        ));

        Ok(Self {
            _watcher: watcher,
            _debounce_task: debounce_task,
            stop_tx,
        })
    }

    /// Stop the file watcher and debounce task.
    pub fn stop(self) {
        let _ = self.stop_tx.try_send(());
    }
}

fn normalized_watch_root(memory_dir: &Path) -> PathBuf {
    let absolute = std::path::absolute(memory_dir).unwrap_or_else(|_| memory_dir.to_path_buf());
    for ancestor in absolute.ancestors() {
        let Ok(mut root) = ancestor.canonicalize() else {
            continue;
        };
        let Ok(missing) = absolute.strip_prefix(ancestor) else {
            continue;
        };
        for component in missing.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    root.pop();
                }
                other => root.push(other),
            }
        }
        return root;
    }
    absolute
}

// #7865: with a missing root its parent is watched, so an event outside the root is never judged.
fn below_watched_root<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    path.strip_prefix(root).ok()
}

/// Check whether a notify event should trigger a sync.
fn should_process_event(event: &Event, root: &Path) -> bool {
    // Only care about file create, modify, remove events
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {}
        _ => return false,
    }

    for path in &event.paths {
        let Some(below_root) = below_watched_root(path, root) else {
            continue;
        };
        let dominated_by_ignored = below_root.components().any(|c| {
            if let Component::Normal(name) = c {
                let name_str = name.to_string_lossy();
                IGNORED_DIR_NAMES
                    .iter()
                    .any(|ignored| name_str.eq_ignore_ascii_case(ignored))
            } else {
                false
            }
        });

        if dominated_by_ignored {
            continue;
        }

        // Only care about .md files (or directory events which might contain .md files)
        if path.is_dir() {
            return true;
        }
        if let Some(ext) = path.extension()
            && ext.eq_ignore_ascii_case("md")
        {
            return true;
        }
    }

    false
}

/// Debounce loop: waits for raw file system events, coalesces them within
/// a time window, then sends a single SyncNow command.
async fn debounce_loop(
    mut raw_rx: mpsc::Receiver<()>,
    mut stop_rx: mpsc::Receiver<()>,
    handle: MemoryHandle,
    debounce_duration: Duration,
) {
    loop {
        // Wait for the first event or stop signal
        tokio::select! {
            event = raw_rx.recv() => {
                if event.is_none() {
                    break; // channel closed
                }
            }
            _ = stop_rx.recv() => {
                break; // stop signal
            }
        }

        // First event received -- start the debounce window
        loop {
            tokio::select! {
                _ = raw_rx.recv() => {
                    // Another event arrived, reset the timer by continuing
                    continue;
                }
                _ = tokio::time::sleep(debounce_duration) => {
                    break;
                }
                _ = stop_rx.recv() => {
                    return; // stop signal
                }
            }
        }

        // Debounce window closed -- trigger sync
        debug!("memory file watcher: debounce window closed, triggering sync");
        if let Err(e) = handle.memory_files_changed().await {
            warn!("memory file watcher: failed to send MemoryFilesChanged: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::worker::MemoryCommand;
    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};

    fn make_event(kind: EventKind, paths: Vec<PathBuf>) -> Event {
        Event {
            kind,
            paths,
            attrs: Default::default(),
        }
    }

    #[test]
    fn test_should_process_event_create_md() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from("/tmp/memory/test.md")],
        );
        assert!(should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_modify_md() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            vec![PathBuf::from("/tmp/memory/test.md")],
        );
        assert!(should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_remove_md() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Remove(RemoveKind::File),
            vec![PathBuf::from("/tmp/memory/test.md")],
        );
        assert!(should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_non_md() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from("/tmp/memory/test.txt")],
        );
        assert!(!should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_ignored_dir() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from("/tmp/memory/.git/refs/test.md")],
        );
        assert!(!should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_node_modules() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Create(CreateKind::File),
            vec![PathBuf::from("/tmp/memory/node_modules/pkg/README.md")],
        );
        assert!(!should_process_event(&event, &watch_dir));
    }

    #[test]
    fn test_should_process_event_access() {
        let watch_dir = PathBuf::from("/tmp/memory");
        let event = make_event(
            EventKind::Access(AccessKind::Read),
            vec![PathBuf::from("/tmp/memory/test.md")],
        );
        assert!(!should_process_event(&event, &watch_dir));
    }

    #[tokio::test]
    async fn test_debounce_coalesces_events() {
        let (raw_tx, raw_rx) = mpsc::channel::<()>(16);
        let (stop_tx, stop_rx) = mpsc::channel::<()>(1);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let handle = MemoryHandle::new(cmd_tx);

        let task = tokio::spawn(debounce_loop(
            raw_rx,
            stop_rx,
            handle,
            Duration::from_millis(50),
        ));

        // Send 10 events rapidly
        for _ in 0..10 {
            raw_tx.send(()).await.unwrap();
        }

        // Wait past debounce window
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Should receive exactly one file-change command.
        let cmd = cmd_rx.try_recv().unwrap();
        assert!(matches!(cmd, MemoryCommand::MemoryFilesChanged));

        // No more commands
        assert!(cmd_rx.try_recv().is_err());

        let _ = stop_tx.send(()).await;
        let _ = task.await;
    }

    #[tokio::test]
    async fn test_debounce_fires_after_quiet_period() {
        let (raw_tx, raw_rx) = mpsc::channel::<()>(16);
        let (stop_tx, stop_rx) = mpsc::channel::<()>(1);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let handle = MemoryHandle::new(cmd_tx);

        let task = tokio::spawn(debounce_loop(
            raw_rx,
            stop_rx,
            handle,
            Duration::from_millis(50),
        ));

        // Send one event
        raw_tx.send(()).await.unwrap();

        // Wait past debounce window
        tokio::time::sleep(Duration::from_millis(150)).await;

        let cmd = cmd_rx.try_recv();
        assert!(cmd.is_ok(), "should fire after debounce period");

        let _ = stop_tx.send(()).await;
        let _ = task.await;
    }

    #[tokio::test]
    async fn test_debounce_separate_windows() {
        let (raw_tx, raw_rx) = mpsc::channel::<()>(16);
        let (stop_tx, stop_rx) = mpsc::channel::<()>(1);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let handle = MemoryHandle::new(cmd_tx);

        let task = tokio::spawn(debounce_loop(
            raw_rx,
            stop_rx,
            handle,
            Duration::from_millis(50),
        ));

        // First burst
        raw_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(cmd_rx.try_recv().is_ok(), "first window should fire");

        // Second burst
        raw_tx.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(cmd_rx.try_recv().is_ok(), "second window should fire");

        let _ = stop_tx.send(()).await;
        let _ = task.await;
    }

    async fn next_command(cmd_rx: &mut mpsc::Receiver<MemoryCommand>) -> MemoryCommand {
        tokio::time::timeout(Duration::from_secs(10), cmd_rx.recv())
            .await
            .expect("the real watcher backend reports the change within 10 s")
            .expect("the memory command channel stays open")
    }

    #[tokio::test]
    async fn real_backend_reports_a_markdown_write_in_a_nested_memory_directory() {
        let home = tempfile::tempdir().unwrap();
        let memory_dir = home.path().join("memory");
        std::fs::create_dir_all(memory_dir.join("notes")).unwrap();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let watcher = MemoryFileWatcher::new(memory_dir.clone(), 20, MemoryHandle::new(cmd_tx))
            .expect("the recommended watcher starts on an existing memory directory");

        std::fs::write(memory_dir.join("notes/topic.md"), "# topic\n").unwrap();

        assert!(matches!(
            next_command(&mut cmd_rx).await,
            MemoryCommand::MemoryFilesChanged
        ));
        watcher.stop();
    }

    #[tokio::test]
    async fn real_backend_reports_the_memory_directory_created_under_its_watched_parent() {
        let home = tempfile::tempdir().unwrap();
        let memory_dir = home.path().join("memory");
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let watcher = MemoryFileWatcher::new(memory_dir.clone(), 20, MemoryHandle::new(cmd_tx))
            .expect("the recommended watcher starts on the parent of a missing memory directory");

        std::fs::create_dir(&memory_dir).unwrap();

        assert!(matches!(
            next_command(&mut cmd_rx).await,
            MemoryCommand::MemoryFilesChanged
        ));
        watcher.stop();
    }

    #[test]
    fn should_process_event_judges_only_the_path_below_the_watched_root() {
        let root = PathBuf::from("/work/venv/memory");
        let removed = make_event(
            EventKind::Remove(RemoveKind::File),
            vec![root.join("gone.md")],
        );
        let removed_below_ignored = make_event(
            EventKind::Remove(RemoveKind::File),
            vec![root.join(".venv/gone.md")],
        );

        assert!(should_process_event(&removed, &root));
        assert!(!should_process_event(&removed_below_ignored, &root));
    }

    #[test]
    fn should_process_event_for_a_missing_root_accepts_only_the_root_and_below() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("memory");
        let sibling = make_event(
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            vec![home.path().join("README.md")],
        );
        let sibling_directory_prefix = make_event(
            EventKind::Create(CreateKind::File),
            vec![home.path().join("memory-notes.md")],
        );
        std::fs::create_dir(&root).unwrap();
        let root_created = make_event(EventKind::Create(CreateKind::Folder), vec![root.clone()]);
        let markdown_under_root = make_event(
            EventKind::Create(CreateKind::File),
            vec![root.join("topic.md")],
        );

        assert!(!should_process_event(&sibling, &root));
        assert!(!should_process_event(&sibling_directory_prefix, &root));
        assert!(should_process_event(&root_created, &root));
        assert!(should_process_event(&markdown_under_root, &root));
    }

    #[tokio::test]
    async fn real_backend_missing_root_ignores_a_sibling_edit_then_reports_the_root_created() {
        let home = tempfile::tempdir().unwrap();
        let memory_dir = home.path().join("memory");
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let watcher = MemoryFileWatcher::new_observed(
            memory_dir.clone(),
            20,
            MemoryHandle::new(cmd_tx),
            move |event, accepted| {
                let _ = event_tx.send((event.clone(), accepted));
            },
        )
        .expect("the recommended watcher starts on the parent of a missing memory directory");

        std::fs::write(home.path().join("README.md"), "# sibling\n").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (event, accepted) = event_rx
                    .recv()
                    .await
                    .expect("watcher event channel stays open");
                if event.paths.iter().any(|path| path.ends_with("README.md")) {
                    assert!(!accepted, "sibling event was accepted: {event:?}");
                    break;
                }
            }
        })
        .await
        .expect("the real watcher reports the sibling file event");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            cmd_rx.try_recv().is_err(),
            "a sibling edit must not trigger a memory sync"
        );

        std::fs::create_dir(&memory_dir).unwrap();
        assert!(matches!(
            next_command(&mut cmd_rx).await,
            MemoryCommand::MemoryFilesChanged
        ));
        watcher.stop();
    }

    #[tokio::test]
    async fn real_backend_aliased_root_reports_markdown_but_not_an_excluded_subdirectory() {
        let home = tempfile::tempdir().unwrap();
        let memory_dir = home.path().join("memory");
        std::fs::create_dir_all(memory_dir.join(".venv")).unwrap();
        std::fs::create_dir(home.path().join(".venv")).unwrap();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let watcher = MemoryFileWatcher::new_observed(
            home.path().join(".venv/../memory"),
            20,
            MemoryHandle::new(cmd_tx),
            move |event, accepted| {
                let _ = event_tx.send((event.clone(), accepted));
            },
        )
        .expect("the recommended watcher starts on an aliased memory directory");

        std::fs::write(memory_dir.join(".venv/vendored.md"), "# vendored\n").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (event, accepted) = event_rx
                    .recv()
                    .await
                    .expect("watcher event channel stays open");
                if event
                    .paths
                    .iter()
                    .any(|path| path.ends_with(".venv/vendored.md"))
                {
                    assert!(!accepted, "excluded event was accepted: {event:?}");
                    break;
                }
            }
        })
        .await
        .expect("the real watcher reports the excluded file event");

        std::fs::write(memory_dir.join("topic.md"), "# topic\n").unwrap();

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (event, accepted) = event_rx
                    .recv()
                    .await
                    .expect("watcher event channel stays open");
                if event
                    .paths
                    .iter()
                    .any(|path| path.ends_with(".venv/vendored.md"))
                {
                    assert!(!accepted, "excluded event was accepted: {event:?}");
                }
                if event
                    .paths
                    .iter()
                    .any(|path| path.ends_with("memory/topic.md"))
                    && accepted
                {
                    break;
                }
            }
        })
        .await
        .expect("the real watcher accepts the markdown file event");

        assert!(matches!(
            next_command(&mut cmd_rx).await,
            MemoryCommand::MemoryFilesChanged
        ));
        watcher.stop();
    }

    #[tokio::test]
    async fn real_backend_aliased_missing_root_reports_its_creation() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".venv")).unwrap();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let watcher = MemoryFileWatcher::new(
            home.path().join(".venv/../memory"),
            20,
            MemoryHandle::new(cmd_tx),
        )
        .expect("the recommended watcher starts on the parent of a missing aliased directory");

        std::fs::create_dir(home.path().join("memory")).unwrap();

        assert!(matches!(
            next_command(&mut cmd_rx).await,
            MemoryCommand::MemoryFilesChanged
        ));
        watcher.stop();
    }
}
