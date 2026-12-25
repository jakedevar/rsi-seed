//! #9517: the Harness file tools treat the old harness's property as blocked.

use super::is_old_harness_property;
use rsi_common::identity::old_harness::Property;
use std::path::PathBuf;

#[test]
fn a_file_tool_path_inside_the_old_harness_is_blocked_and_the_seeds_own_is_not() {
    let scratch = tempfile::Builder::new()
        .prefix("seed-harness-tools-")
        .tempdir_in("/tmp")
        .expect("scratch");
    let home = scratch.path().canonicalize().expect("canonical").join("u");
    std::fs::create_dir_all(home.join(".rsi/sandboxes/aaaa")).expect("old");
    let property = Property::for_user_homes(std::slice::from_ref(&home));
    for blocked in [
        home.join(".rsi/sandboxes/aaaa/src/lib.rs"),
        home.join(".rsi/rsi.db"),
        home.join("rsi/Cargo.toml"),
        home.join("work/../.rsi/vault/x"),
        PathBuf::from("/srv/rsi-build/build-targets/t/debug/x"),
    ] {
        assert!(
            is_old_harness_property(&blocked, &property),
            "{}",
            blocked.display()
        );
    }
    for open in [
        home.join(".rsi-seed/sandboxes/bbbb/src/lib.rs"),
        home.join("work/x.rs"),
        PathBuf::from("relative/.rsi/x"),
    ] {
        assert!(
            !is_old_harness_property(&open, &property),
            "{}",
            open.display()
        );
    }
}

// #9517 follow-up: the predicate the file tools ask, and the tools themselves, against the
// host's own list. The old home here lies outside every listed root and is known only by its
// database, so the test is true on any host.
#[tokio::test]
async fn the_file_tools_refuse_a_file_in_an_old_harness_home() {
    use super::file::{ReadFileTool, WriteFileTool};
    use super::{HarnessTool, is_system_blocked};
    let scratch = tempfile::Builder::new()
        .prefix("seed-file-tools-")
        .tempdir_in("/tmp")
        .expect("scratch");
    let root = scratch.path().canonicalize().expect("canonical");
    let old_sandbox = root.join("elsewhere/sandboxes/x");
    std::fs::create_dir_all(&old_sandbox).expect("old sandbox");
    let marker = root.join("elsewhere/rsi.db");
    std::fs::write(&marker, b"").expect("marker");
    let secret = old_sandbox.join("notes.txt");
    std::fs::write(&secret, b"theirs").expect("file");

    assert!(is_system_blocked(&secret));
    assert!(is_system_blocked(&old_sandbox.join("new.txt")));
    // A session whose working directory is the old sandbox: every file it names is refused.
    let read = ReadFileTool
        .execute(serde_json::json!({"path": "notes.txt"}), &old_sandbox)
        .await;
    assert!(!read.success, "{read:?}");
    assert!(
        read.error_msg
            .as_deref()
            .is_some_and(|error| error.contains("blocked")),
        "{read:?}"
    );
    let write = WriteFileTool
        .execute(
            serde_json::json!({"path": "new.txt", "content": "ours"}),
            &old_sandbox,
        )
        .await;
    assert!(!write.success, "{write:?}");
    assert!(!old_sandbox.join("new.txt").exists());
    assert_eq!(std::fs::read(&secret).expect("still there"), b"theirs");

    // The same tree once it no longer holds what an old home holds is an ordinary tree.
    std::fs::remove_file(&marker).expect("unmark");
    assert!(!is_system_blocked(&secret));
    let read = ReadFileTool
        .execute(serde_json::json!({"path": "notes.txt"}), &old_sandbox)
        .await;
    assert!(read.success, "{read:?}");
}
