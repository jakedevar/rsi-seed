// #7665: the shared confined read.

use super::*;
use rsi_common::spill::SpillMeta;

const OWN: &str = "11111111-2222-4333-8444-555555555555";
const OTHER: &str = "22222222-2222-4333-8444-555555555555";

fn stored(root: &Path, session: &str, text: &str) {
    let meta = SpillMeta {
        tool: "shell",
        command: None,
        exit: Some(0),
    };
    spill::store(root, session, &meta, text.as_bytes()).unwrap();
}

#[test]
fn a_handle_is_two_plain_components_within_the_bound() {
    assert_eq!(split_handle("abc-1/7"), Some(("abc-1", "7")));
    for bad in ["../x/1", "a/b/c", "a", "/1", "a/", "a/..", "a b/1"] {
        assert_eq!(split_handle(bad), None, "{bad}");
    }
    assert_eq!(
        split_handle(&format!("{}/1", "k".repeat(MAX_HANDLE_BYTES))),
        None
    );
}

#[test]
fn only_the_callers_full_key_is_read() {
    let dir = tempfile::tempdir().unwrap();
    stored(dir.path(), OWN, "mine\n");
    stored(dir.path(), OTHER, "theirs\n");
    let own: Uuid = OWN.parse().unwrap();

    let read = read_own_output(dir.path(), OWN, "1", Some(own)).unwrap();
    assert_eq!(read.bytes, b"mine\n");
    assert!(
        read.meta
            .is_some_and(|meta| meta.starts_with("shell, stored "))
    );

    assert_eq!(
        read_own_output(dir.path(), OTHER, "1", Some(own)).err(),
        Some(SpillAccess::Foreign)
    );
    assert_eq!(
        read_own_output(dir.path(), OWN, "1", None).err(),
        Some(SpillAccess::Foreign)
    );
    assert_eq!(
        read_own_output(dir.path(), OWN, "9", Some(own)).err(),
        Some(SpillAccess::Unavailable)
    );
}
