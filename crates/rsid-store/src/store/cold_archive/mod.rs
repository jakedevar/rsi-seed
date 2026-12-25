//! Cold-storage archive of old session data (#2384).
//!
//! The daemon moves the bulky, non-`Message` rows of old `Archived`/`Deleted`
//! sessions (`conversation_events` and their `conversation_event_provenance`)
//! into append-only `SQLite` archive files of per-session zstd chunks under the
//! cold-archive directory. The live database keeps the session row, every
//! `Message` row, the newest rows and any row another table points at, plus an
//! index of what was archived (`cold_archive_files`, `cold_archive_sessions`,
//! `cold_archive_runs`, migration V176).
//!
//! **Slice S1: stage and verify.** A pass selects the cold set (`candidates`),
//! encodes each session's movable rows (`format`), writes them to the archive
//! with an fsync (`writer`) and reads them back to verify (`pass`). Writing is
//! stage -> fsync -> read back and verify, and every step is recorded durably, so
//! a crash at any point loses nothing and the next pass picks up where it
//! stopped.
//!
//! **Slice S2: cold reads and restore.** [`reader`] merges a cold session's
//! archived rows with its live tail behind one store function
//! (`Store::merge_cold_events`), so every transcript reader returns the same
//! transcript it returned before the move; a missing or corrupt archive is the
//! typed `cold_archive_unavailable`, never a short transcript. [`restore`] puts
//! the rows back under a compare-and-set fence on the index row. The move itself
//! (P6) existed only as a test seam in that slice (`move_seam`).
//!
//! **Slice S4: move, reclaim, notices.** A `move` pass ([`mover`]) deletes a
//! session's archived rows from the live tables only after its chunks were read
//! back and checked against their digests in the same pass, only while a fresh
//! backup of the database exists ([`backup`]), and only after the live rows
//! still hash to what was archived. Freed pages are reclaimed in small
//! incremental steps; the one-time file compaction runs in an isolated helper
//! process at a supervised restart ([`reclaim`]). Every failure raises an
//! operator notice ([`notices`]).
//!
//! Plan: `thoughts/shared/plans/2026-10-14-cold-storage-archive.md`.

mod candidates;
mod index;
#[cfg(any(test, feature = "test-seam"))]
mod move_seam;
pub mod mover;
pub mod notices;
mod pass;
mod reader;
pub mod reclaim;
mod restore;
mod status;

#[cfg(test)]
#[path = "move_tests.rs"]
mod move_tests;
#[cfg(test)]
#[path = "read_classes.rs"]
mod read_classes;
#[cfg(test)]
#[path = "read_tests.rs"]
mod read_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;

pub use candidates::{EVENTS_TABLE, HOLD_CODES};
#[cfg(any(test, feature = "test-seam"))]
pub use format::stream_stats;
pub use format::{ROW_CODEC, ZSTD_LEVEL};
pub use index::{ColdFileRow, ColdRunRow, ColdSessionRow, RunSummary, StageIntent};
#[cfg(any(test, feature = "test-seam"))]
pub use move_seam::{MoveOutcome, MoveReceipt};
pub use pass::{
    ColdStoreAccess, DirectStoreAccess, MoveRefusal, PassLimits, PassParams, SessionError,
    StageReport, VerifyReport, lower_current_thread_priority, open_read_connection, run_move_pass,
    run_stage_pass, run_verify_pass,
};
pub use reader::{
    ColdArchiveStream, ColdRef, ColdSessionStorage, OVER_BOUND_CODE,
    PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES, UNAVAILABLE_CODE, is_unavailable_error,
    paste_reference_archive_bound, unavailable_error,
};
#[cfg(any(test, feature = "test-seam"))]
pub use reader::{PasteBoundOverride, override_paste_reference_archive_bound_for_test};
pub use restore::{
    ColdRestoreCommit, DecodedColdSession, RESTORE_ATTEMPTS, RestoreReceipt, decode_cold_session,
};
pub use rsid_config::cold_archive_settings::{
    COLD_AFTER_DAYS_DEFAULT, COLD_AFTER_DAYS_MAX, COLD_AFTER_DAYS_MIN,
    COLD_ARCHIVE_ENABLED_DEFAULT, check_archive_dir, default_forbidden_roots, forbidden_roots_for,
    resolve_real_path, validate_archive_dir_setting, validate_archive_dir_setting_with,
};
pub use status::{ColdArchiveStatus, ColdFileStatus, LiveDbStatus};
pub use writer::{
    ARCHIVE_APPLICATION_ID, ARCHIVE_FORMAT_VERSION, archive_file_name, archive_month,
};

#[cfg(any(test, feature = "test-seam"))]
pub use rsid_store_archive::store::cold_archive::live_connections;
pub use rsid_store_archive::store::cold_archive::{
    ColdError, ColdMode, ColdResult, ColdSettings, backup, failpoint, resolve_archive_dir,
};
use rsid_store_archive::store::cold_archive::{format, writer};

/// The archived share of a session's event count (`state = 'cold'` only): added
/// to the live `COUNT(*)` it gives the logical count, which does not change when
/// the session moves to the archive or is restored (plan §4.1, class *logical
/// aggregate*). Every production statement that reads the logical count repeats
/// this text verbatim (the SQL at a sink must be statically known to the
/// protected-DML audit); `logical_aggregate_statements_share_one_expression`
/// compares them with this constant.
pub const LOGICAL_ARCHIVED_COUNT_SQL: &str = "COALESCE((SELECT archived_event_count FROM cold_archive_sessions WHERE session_id = ?1 AND state = 'cold'), 0)";
/// The archived share of a session's `SUM(LENGTH(content))`.
pub const LOGICAL_ARCHIVED_CONTENT_LEN_SQL: &str = "COALESCE((SELECT archived_content_len FROM cold_archive_sessions WHERE session_id = ?1 AND state = 'cold'), 0)";
/// The logical event count of session `?1`: live rows plus the rows archived for
/// a cold session, in one statement (plan `LOGICAL_EVENT_COUNT_SQL`).
pub const LOGICAL_EVENT_COUNT_SQL: &str = "SELECT (SELECT COUNT(*) FROM conversation_events WHERE session_id = ?1) + COALESCE((SELECT archived_event_count FROM cold_archive_sessions WHERE session_id = ?1 AND state = 'cold'), 0)";
/// The archived share of the database-wide `COUNT(*)` of `conversation_events`
/// (every `cold` session). Added to the live count it is the logical total the
/// portable-bundle manifest records for the table (plan §4.1, class *logical
/// aggregate*, slice S3).
pub const LOGICAL_ARCHIVED_TOTAL_COUNT_SQL: &str =
    "SELECT COALESCE(SUM(archived_event_count), 0) FROM cold_archive_sessions WHERE state = 'cold'";
