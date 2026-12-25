//! The idempotency keys of the sends whose outcome is unknown, in a file of
//! the terminal's own state, so that they outlive the terminal.
//!
//! A send of an unchanged text travels under the key it was first sent with,
//! and the daemon keeps one message per key. The App holds those keys while it
//! runs. This file holds them for the next start: per key the session, the
//! SHA-256 of the text (never the text), the key, the way it was sent and the
//! time after which it is not used any more.
//!
//! The file is replaced whole: a temporary file in the same directory, made
//! with mode 0600 on unix, then a rename. Anything wrong with it when it is
//! read (missing, not a regular file, too large, not this format, an unknown
//! field, too many entries) makes it count as no file, and the next write
//! replaces it. A link in its place is not followed: the open refuses it.
//! Nothing read from it becomes a command or a path.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

/// How long after its send a kept key is still used: ten minutes.
pub(crate) const LIFETIME_SECONDS: i64 = 600;

/// The most entries of one way of sending the file holds: the eight keys the
/// App keeps for sends whose outcome is unknown, and the one in flight.
pub(crate) const MAX_PER_WAY: usize = 9;

/// A file longer than this is not read. A full file is under 6 KiB.
const MAX_FILE_BYTES: u64 = 16 * 1024;

const VERSION: u32 = 1;

/// Numbers the temporary files of this process, so that one left behind by a
/// failed write never stands in the way of the next.
static TEMPORARY_NUMBER: AtomicU64 = AtomicU64::new(0);

/// Which request carried the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SendWay {
    /// `ContinueSession`.
    Continue,
    /// `QueueOperatorMessage`.
    Queue,
}

/// The SHA-256 of a sent text, as `sha256:` and 64 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct TextDigest(String);

impl TextDigest {
    pub(crate) fn of(text: &str) -> Self {
        Self(sha256_of(text.as_bytes()))
    }

    /// Whether this is the digest of exactly `text`.
    pub(crate) fn is_of(&self, text: &str) -> bool {
        *self == Self::of(text)
    }

    fn is_well_formed(&self) -> bool {
        let Some(hex) = self.0.strip_prefix("sha256:") else {
            return false;
        };
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

/// The one place the terminal computes a SHA-256.
fn sha256_of(bytes: &[u8]) -> String {
    rsi_common::rolling_health::sha256(bytes)
}

/// One send whose outcome is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnconfirmedSend {
    pub(crate) session_id: Uuid,
    pub(crate) text_sha256: TextDigest,
    pub(crate) idempotency_key: Uuid,
    pub(crate) way: SendWay,
    pub(crate) expires_at: DateTime<Utc>,
}

impl UnconfirmedSend {
    /// The send of `text` to `session_id` under `idempotency_key` at `sent_at`.
    pub(crate) fn new(
        session_id: Uuid,
        text: &str,
        idempotency_key: Uuid,
        way: SendWay,
        sent_at: DateTime<Utc>,
    ) -> Self {
        Self {
            session_id,
            text_sha256: TextDigest::of(text),
            idempotency_key,
            way,
            expires_at: sent_at + chrono::Duration::seconds(LIFETIME_SECONDS),
        }
    }

    /// Whether the file may hold this entry at `now`: its time has not come,
    /// and it does not lie further ahead than a send made at `now` would put
    /// it (a clock that went back, or a file that was not written here).
    fn is_current_at(&self, now: DateTime<Utc>) -> bool {
        now < self.expires_at
            && self.expires_at <= now + chrono::Duration::seconds(LIFETIME_SECONDS)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileContent {
    version: u32,
    sends: Vec<UnconfirmedSend>,
}

/// Where the file is: one of the state files.
pub(crate) fn path() -> std::path::PathBuf {
    super::state_file_path(super::StateFile::UnconfirmedSends)
}

/// The entries of the file that may still be used at `now`. No entry when the
/// file is missing or is not what [`save`] writes.
pub(crate) fn load(now: DateTime<Utc>) -> Vec<UnconfirmedSend> {
    let sends = read(&path()).unwrap_or_default();
    sends
        .into_iter()
        .filter(|send| send.is_current_at(now))
        .collect()
}

fn count_of(sends: &[UnconfirmedSend], way: SendWay) -> usize {
    sends.iter().filter(|send| send.way == way).count()
}

/// Every entry of the file at `path`, or `None` when it is to count as no
/// file.
fn read(path: &Path) -> Option<Vec<UnconfirmedSend>> {
    entries_of(open_without_following(path)?)
}

/// The file at `path`, opened for reading, or `None` when no regular file is
/// there. On unix the open itself carries `O_NOFOLLOW` and `O_NONBLOCK`: a
/// link in the file's place is refused by the kernel and never followed, and
/// a FIFO there does not hold the open. Directories above the file are
/// followed as usual.
fn open_without_following(path: &Path) -> Option<std::fs::File> {
    rsi_common::asset_fs::open_regular_file_nofollow(path).ok()
}

/// Every entry of the opened `file`, or `None` when it is to count as no
/// file. The kind and the size are asked of the opened file, so what they
/// say holds for the bytes that are read, whatever stands at the path by
/// then.
fn entries_of(file: std::fs::File) -> Option<Vec<UnconfirmedSend>> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let content: FileContent = serde_json::from_slice(&bytes).ok()?;
    if content.version != VERSION {
        return None;
    }
    let sends = content.sends;
    let too_many = [SendWay::Continue, SendWay::Queue]
        .into_iter()
        .any(|way| count_of(&sends, way) > MAX_PER_WAY);
    if too_many {
        return None;
    }
    if sends.iter().any(|send| !send.text_sha256.is_well_formed()) {
        return None;
    }
    Some(sends)
}

/// Replace the file with `sends`, without the entries whose time has come at
/// `now`, and with at most [`MAX_PER_WAY`] of each way (those that expire
/// last). A failure is logged and changes nothing the App holds.
pub(crate) fn save(sends: &[UnconfirmedSend], now: DateTime<Utc>) {
    let mut kept: Vec<UnconfirmedSend> = sends
        .iter()
        .filter(|send| send.is_current_at(now))
        .cloned()
        .collect();
    // Oldest first, so the entries past the bound are the first of their way.
    kept.sort_by_key(|send| send.expires_at);
    for way in [SendWay::Continue, SendWay::Queue] {
        let mut past_the_bound = count_of(&kept, way).saturating_sub(MAX_PER_WAY);
        kept.retain(|send| {
            if send.way != way {
                return true;
            }
            let Some(left) = past_the_bound.checked_sub(1) else {
                return true;
            };
            past_the_bound = left;
            false
        });
    }
    let content = FileContent {
        version: VERSION,
        sends: kept,
    };
    let Ok(text) = serde_json::to_string_pretty(&content) else {
        return;
    };
    if let Err(error) = replace(&path(), text.as_bytes()) {
        tracing::warn!(%error, "The kept keys of unconfirmed sends were not written");
    }
}

/// Write `bytes` to a new file beside `path` and rename it over `path`. The
/// temporary file is private from the moment it exists; when the write or the
/// rename fails it is removed again.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the state file has no directory"))?;
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(
        ".unconfirmed-sends.{}.{}.tmp",
        std::process::id(),
        TEMPORARY_NUMBER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "11111111-0000-4000-8000-000000000001";
    const KEY: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
    const HELLO_SHA256: &str =
        "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn id(text: &str) -> Uuid {
        text.parse().expect("a UUID")
    }

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("a time")
    }

    fn noon() -> DateTime<Utc> {
        at("2026-12-25T12:00:00Z")
    }

    fn send(session: Uuid, text: &str, way: SendWay) -> UnconfirmedSend {
        UnconfirmedSend::new(session, text, Uuid::new_v4(), way, noon())
    }

    /// Put `content` where the state file is, as another program might.
    fn put(content: &[u8]) {
        let path = path();
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
        std::fs::write(&path, content).expect("the file");
    }

    fn file_text() -> String {
        std::fs::read_to_string(path()).expect("the state file")
    }

    #[test]
    fn the_file_is_a_state_file_beside_the_others_and_in_the_seed_home_in_production() {
        assert_eq!(
            path().parent(),
            crate::state::state_file_path(crate::state::StateFile::Persisted).parent()
        );
        assert_eq!(
            path().file_name().and_then(|name| name.to_str()),
            Some("unconfirmed-sends.json")
        );
        assert_eq!(
            crate::state::StateFile::UnconfirmedSends.production_path(),
            rsi_common::identity::data_path("unconfirmed-sends.json", "unconfirmed-sends.json")
        );
    }

    #[test]
    fn the_digest_is_the_sha256_of_the_text_and_matches_that_text_only() {
        let digest = TextDigest::of("hello");
        assert_eq!(digest.0, HELLO_SHA256);
        assert!(digest.is_well_formed());
        assert!(digest.is_of("hello"));
        assert!(!digest.is_of("hello "));
        assert!(!digest.is_of("Hello"));
    }

    #[test]
    fn the_file_holds_the_digest_the_key_the_way_and_the_time_and_never_the_text() {
        let secret = "text-that-must-not-be-written-down";
        let kept = [
            UnconfirmedSend::new(id(SESSION), "hello", id(KEY), SendWay::Continue, noon()),
            send(Uuid::new_v4(), secret, SendWay::Queue),
        ];
        save(&kept, noon());

        let text = file_text();
        let hello = format!(
            "    {{\n      \"session_id\": \"{SESSION}\",\n      \"text_sha256\": \"{HELLO_SHA256}\",\n      \
             \"idempotency_key\": \"{KEY}\",\n      \"way\": \"continue\",\n      \
             \"expires_at\": \"2026-12-25T12:10:00Z\"\n    }}"
        );
        assert!(
            text.starts_with("{\n  \"version\": 1,\n  \"sends\": [\n"),
            "{text}"
        );
        assert!(text.contains(&hello), "{text}");
        assert!(text.contains("\"way\": \"queue\""), "{text}");
        assert_eq!(text.matches("hello").count(), 0, "{text}");
        assert_eq!(text.matches(secret).count(), 0, "{text}");
        assert_eq!(load(noon()), kept);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_when_it_is_made_and_when_it_replaces_one_that_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let mode = || {
            std::fs::metadata(path())
                .expect("the state file")
                .permissions()
                .mode()
                & 0o777
        };

        save(&[send(Uuid::new_v4(), "one", SendWay::Continue)], noon());
        assert_eq!(mode(), 0o600);

        std::fs::set_permissions(path(), std::fs::Permissions::from_mode(0o644))
            .expect("a readable file");
        save(&[send(Uuid::new_v4(), "two", SendWay::Queue)], noon());
        assert_eq!(mode(), 0o600, "the file is replaced, not written into");

        let directory = path().parent().expect("a directory").to_path_buf();
        let left: Vec<String> = std::fs::read_dir(directory)
            .expect("the directory")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert_eq!(left, Vec::<String>::new(), "no temporary file is left");
    }

    #[test]
    fn an_entry_whose_time_has_come_is_not_read_and_is_gone_at_the_next_write() {
        let old = send(Uuid::new_v4(), "old", SendWay::Continue);
        save(std::slice::from_ref(&old), noon());
        let one_second_before = at("2026-12-25T12:09:59Z");
        let ten_minutes_after = at("2026-12-25T12:10:00Z");
        assert_eq!(load(one_second_before), [old.clone()]);
        assert!(load(ten_minutes_after).is_empty());
        assert!(file_text().contains("12:10:00Z"), "the read wrote nothing");

        let new = UnconfirmedSend::new(
            Uuid::new_v4(),
            "new",
            Uuid::new_v4(),
            SendWay::Queue,
            ten_minutes_after,
        );
        save(&[old, new.clone()], ten_minutes_after);
        assert_eq!(file_text().matches("session_id").count(), 1);
        assert_eq!(load(ten_minutes_after), [new]);
    }

    #[test]
    fn an_entry_that_lies_further_ahead_than_a_send_could_put_it_is_not_read() {
        let kept = send(Uuid::new_v4(), "hello", SendWay::Continue);
        save(std::slice::from_ref(&kept), noon());
        assert_eq!(load(noon()), [kept]);
        assert!(load(at("2026-12-25T11:59:59Z")).is_empty());
    }

    #[test]
    fn the_file_holds_at_most_nine_of_each_way_the_newest() {
        let minute = |n: i64| noon() + chrono::Duration::minutes(n);
        let sent_at = |n: i64, way| {
            UnconfirmedSend::new(Uuid::new_v4(), "text", Uuid::new_v4(), way, minute(n))
        };
        // Eleven queue sends, one a minute, and two continues.
        let mut sends: Vec<UnconfirmedSend> = (0..11).map(|n| sent_at(n, SendWay::Queue)).collect();
        sends.push(sent_at(3, SendWay::Continue));
        sends.push(sent_at(4, SendWay::Continue));

        // At minute 10 the first send has run out; of the ten queue sends
        // left, the oldest does not fit.
        save(&sends, minute(10));
        let read = load(minute(10));
        assert_eq!(count_of(&read, SendWay::Queue), MAX_PER_WAY);
        assert_eq!(count_of(&read, SendWay::Continue), 2);
        assert!(!read.contains(&sends[0]), "expired");
        assert!(!read.contains(&sends[1]), "the oldest that had not expired");
        assert!(read.contains(&sends[2]));
        assert!(read.contains(&sends[10]));
    }

    #[test]
    fn a_file_that_is_not_what_the_terminal_writes_counts_as_no_file() {
        let entry = |extra: &str| {
            format!(
                "{{\"session_id\":\"{SESSION}\",\"text_sha256\":\"{HELLO_SHA256}\",\
                 \"idempotency_key\":\"{KEY}\",\"way\":\"continue\",\
                 \"expires_at\":\"2026-12-25T12:10:00Z\"{extra}}}"
            )
        };
        let file =
            |entries: &[String]| format!("{{\"version\":1,\"sends\":[{}]}}", entries.join(","));

        // What the terminal writes is read.
        put(file(&[entry("")]).as_bytes());
        assert_eq!(load(noon()).len(), 1);

        let ten = vec![entry(""); MAX_PER_WAY + 1];
        let padded = format!(
            "{}{}",
            file(&[entry("")]),
            " ".repeat(MAX_FILE_BYTES as usize)
        );
        let broken: [(&str, Vec<u8>); 11] = [
            ("empty", Vec::new()),
            ("not JSON", b"not json at all".to_vec()),
            ("cut off", file(&[entry("")]).as_bytes()[..40].to_vec()),
            ("not UTF-8", vec![0xff, 0xfe, 0x00, 0x7b]),
            (
                "another version",
                file(&[entry("")])
                    .replace("\"version\":1", "\"version\":2")
                    .into_bytes(),
            ),
            (
                "an unknown field in an entry",
                file(&[entry(",\"text\":\"hello\"")]).into_bytes(),
            ),
            (
                "an unknown field beside the list",
                file(&[entry("")])
                    .replace("\"version\":1", "\"version\":1,\"note\":\"x\"")
                    .into_bytes(),
            ),
            (
                "more entries of one way than the bound",
                file(&ten).into_bytes(),
            ),
            (
                "a digest that is not one",
                file(&[entry("")])
                    .replace(HELLO_SHA256, "sha256:../../x")
                    .into_bytes(),
            ),
            (
                "a way the terminal does not know",
                file(&[entry("")]).replace("continue", "exec").into_bytes(),
            ),
            ("too large", padded.into_bytes()),
        ];
        for (what, bytes) in broken {
            put(&bytes);
            assert!(load(noon()).is_empty(), "{what}");
        }

        // The next write replaces it.
        let kept = send(Uuid::new_v4(), "hello", SendWay::Queue);
        save(std::slice::from_ref(&kept), noon());
        assert_eq!(load(noon()), [kept]);
    }

    #[test]
    fn a_missing_file_and_a_directory_in_its_place_count_as_no_file() {
        assert!(load(noon()).is_empty(), "no file yet");

        std::fs::create_dir_all(path()).expect("a directory where the file would be");
        assert!(load(noon()).is_empty());
        // A write cannot replace a directory; it fails and leaves nothing.
        save(&[send(Uuid::new_v4(), "hello", SendWay::Continue)], noon());
        assert!(load(noon()).is_empty());
        let directory = path().parent().expect("a directory").to_path_buf();
        let temporary = std::fs::read_dir(directory)
            .expect("the directory")
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            })
            .count();
        assert_eq!(temporary, 0, "the failed write removed its temporary file");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_and_a_link_in_its_place_count_as_no_file() {
        use std::os::unix::fs::PermissionsExt;
        let kept = send(Uuid::new_v4(), "hello", SendWay::Continue);
        save(std::slice::from_ref(&kept), noon());
        let target = path().with_file_name("elsewhere.json");
        std::fs::copy(path(), &target).expect("a copy");

        // A symbolic link to a well-formed file is not followed.
        std::fs::remove_file(path()).expect("the file");
        std::os::unix::fs::symlink(&target, path()).expect("a link");
        assert!(load(noon()).is_empty(), "a link is not the terminal's file");

        // The next write puts a file of the terminal's own in the link's
        // place and leaves what the link pointed at alone.
        let next = send(Uuid::new_v4(), "next", SendWay::Queue);
        save(std::slice::from_ref(&next), noon());
        assert!(
            std::fs::symlink_metadata(path())
                .expect("the file")
                .is_file(),
            "the link was replaced by a file"
        );
        assert_eq!(load(noon()), [next.clone()]);
        let untouched = std::fs::read_to_string(&target).expect("the other file");
        assert!(untouched.contains(&kept.idempotency_key.to_string()));

        // No permission to read: no file. (A process that may read anything
        // reads it; then the entry is simply read.)
        std::fs::set_permissions(path(), std::fs::Permissions::from_mode(0o000))
            .expect("an unreadable file");
        let read = load(noon());
        assert!(read.is_empty() || read == [next], "{read:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_refused_by_the_open_itself_and_what_is_read_is_the_file_that_was_opened() {
        let other = send(Uuid::new_v4(), "other", SendWay::Queue);
        save(std::slice::from_ref(&other), noon());
        let target = path().with_file_name("elsewhere.json");
        std::fs::copy(path(), &target).expect("a copy");
        let kept = send(Uuid::new_v4(), "hello", SendWay::Continue);
        save(std::slice::from_ref(&kept), noon());

        let opened = open_without_following(&path()).expect("the terminal's own file");

        std::fs::remove_file(path()).expect("the file");
        std::os::unix::fs::symlink(&target, path()).expect("a link");
        let through_the_link = std::fs::read_to_string(path()).expect("the link's target");
        assert!(
            through_the_link.contains(&other.idempotency_key.to_string()),
            "the link leads to a well-formed file"
        );
        assert!(
            open_without_following(&path()).is_none(),
            "the open refuses the link with no check before it"
        );
        assert!(load(noon()).is_empty());
        assert_eq!(
            entries_of(opened),
            Some(vec![kept]),
            "the file that was opened is read, not what stands at the path now"
        );

        let small = path().with_file_name("small.json");
        std::fs::write(&small, &through_the_link).expect("a file within the bound");
        assert_eq!(
            entries_of(std::fs::File::open(&small).expect("the small file")),
            Some(vec![other])
        );
        let large = path().with_file_name("large.json");
        let padded = format!("{through_the_link}{}", " ".repeat(MAX_FILE_BYTES as usize));
        std::fs::write(&large, padded).expect("a file over the bound");
        assert_eq!(
            entries_of(std::fs::File::open(&large).expect("the large file")),
            None,
            "the size is the opened file's"
        );
        let directory = path().parent().expect("a directory").to_path_buf();
        assert_eq!(
            entries_of(std::fs::File::open(directory).expect("the directory")),
            None,
            "the kind is the opened file's"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_the_files_place_counts_as_no_file_and_does_not_hold_the_read() {
        let directory = path().parent().expect("a directory").to_path_buf();
        std::fs::create_dir_all(directory).expect("the directory");
        nix::unistd::mkfifo(
            path().as_path(),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .expect("a FIFO");

        assert!(open_without_following(&path()).is_none());
        assert!(load(noon()).is_empty());

        let next = send(Uuid::new_v4(), "next", SendWay::Queue);
        save(std::slice::from_ref(&next), noon());
        assert!(
            std::fs::symlink_metadata(path())
                .expect("the file")
                .is_file(),
            "the FIFO was replaced by a file"
        );
        assert_eq!(load(noon()), [next]);
    }
}
