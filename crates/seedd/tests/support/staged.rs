//! Launching a fresh executable can race a sibling test's fork. The child
//! inherits the writer until exec, even with close-on-exec set.
use std::io;
use std::path::Path;
use std::process::{Child, Command, Output};

use rsid_core::process_control::{SETTLE_BOUND, retry_busy, wait_for_no_writers};

pub fn start<T>(attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_busy(attempt, std::thread::sleep)
}

pub trait StagedCommand {
    fn spawn_staged(&mut self) -> io::Result<Child>;
    fn output_staged(&mut self) -> io::Result<Output>;
}

impl StagedCommand for Command {
    fn spawn_staged(&mut self) -> io::Result<Child> {
        start(|| self.spawn())
    }

    fn output_staged(&mut self) -> io::Result<Output> {
        start(|| self.output())
    }
}

/// When a shell or the daemon does the exec, we cannot retry its spawn
/// from the test. Drain inherited writers before handing over the file.
pub fn ready(path: &Path) {
    assert!(
        wait_for_no_writers(path, SETTLE_BOUND),
        "still open for writing: {}",
        path.display()
    );
}
